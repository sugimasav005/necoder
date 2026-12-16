use crate::workspace::*;
use project::file_operations::{FileOperation, UndoError};

impl Workspace {
    pub(crate) fn explorer_mode(&self, cx: &App) -> ExplorerView {
        self.explorer.read(cx).view()
    }

    pub(crate) fn explorer_naming(&self, cx: &App) -> Option<ExplorerNaming> {
        self.explorer.read(cx).naming()
    }

    pub(crate) fn explorer_context_menu(&self, cx: &App) -> Option<ExplorerContextMenu> {
        self.explorer.read(cx).context_menu()
    }

    /// フォーカスをエクスプローラへ（⌘Z をファイル操作の取り消しにする・H30）。命名の入力中は
    /// 入力欄から奪わない（打ちかけの名前へのキーが消える）。
    pub(crate) fn focus_explorer(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.explorer_naming(cx).is_some() {
            return;
        }
        let handle = self.chrome.explorer_focus.clone();
        window.focus(&handle, cx);
    }

    /// エクスプローラにフォーカスがある間のキー。Escape は開いているもの（破棄の確認・右クリック
    /// メニュー）を先に閉じ、何も無ければ作業面へ戻る（レールと同じ抜け口）。
    pub(crate) fn on_explorer_key_down(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if event.keystroke.key != "escape" || event.keystroke.modifiers.modified() {
            return;
        }
        if self.explorer_naming(cx).is_some() {
            return; // 命名は自分の Escape で取り消す（`on_naming_key_down`）
        }
        if self.explorer.read(cx).discard_confirm().is_some() {
            self.cancel_discard(cx);
        } else if self.explorer.read(cx).delete_confirm().is_some() {
            self.cancel_delete(cx);
        } else if self.explorer_context_menu(cx).is_some() {
            self.hide_context_menu(cx);
            cx.notify();
        } else if self
            .active_slot()
            .is_some_and(|slot| slot.explorer.selection.len() > 1)
        {
            // 複数を選んでいれば、まず 1 件（いま触った項目）に戻す。次の Esc で作業面へ。
            let active = self.project_sessions.active;
            if let Some(slot) = self.project_sessions.slot_mut(active) {
                slot.explorer.selection.collapse_to_primary();
            }
            cx.notify();
        } else {
            self.focus_session_surface(false, false, window, cx);
        }
        cx.stop_propagation();
    }

    /// 1 回のユーザー操作ぶんのファイル操作を、アクティブ project の取り消し履歴へ積む。
    pub(crate) fn record_file_operations(&mut self, operations: Vec<FileOperation>) {
        let active = self.project_sessions.active;
        if let Some(slot) = self.project_sessions.slot_mut(active) {
            slot.explorer.history.record(operations);
        }
    }

    /// アクティブ project の host でファイル操作を走らせ、終わったら `finish` を呼ぶ。手元も接続先も
    /// 背景で回す（UI スレッドでディスクやゴミ箱・SSH を待たない）。以前は手元だけその場で回しており、
    /// ゴミ箱（mac は `/usr/bin/trash` / Finder の起動を 1 件ずつ待つ・Windows は SHFileOperation の
    /// 終わりを待つ）や大きなフォルダの複製の間、画面が固まっていた（2026-11-30）。背景で回している
    /// 間に別の project へ移ったら、`finish` は呼ばずにその project のツリーだけ読み直す（取り消しの
    /// 履歴や選択を、今見ている別の project へ混ぜない）。
    pub(crate) fn run_file_operation<R: Send + 'static>(
        &mut self,
        work: impl FnOnce(&dyn host::Host) -> R + Send + 'static,
        finish: impl FnOnce(&mut Self, R, &mut Window, &mut Context<Self>) + 'static,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(worktree) = self.active_worktree() else {
            return;
        };
        let host = worktree.host().clone();
        let index = self.project_sessions.active;
        cx.spawn_in(window, async move |workspace, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { work(host.as_ref()) })
                .await;
            let finished = workspace.update_in(cx, |workspace, window, cx| {
                if workspace.project_sessions.active == index {
                    finish(workspace, result, window, cx);
                } else {
                    workspace.refresh_explorer_for(index, cx);
                }
            });
            if let Err(error) = finished {
                eprintln!("ファイル操作の後始末ができない: {error:#}");
            }
        })
        .detach();
    }

    /// ファイル操作の失敗を画面で知らせる（以前はコンソールだけで、押しても何も起きないように見えた）。
    fn report_file_operation_failure(&mut self, error: &anyhow::Error, cx: &mut Context<Self>) {
        self.push_failure_toast(
            SharedString::from(
                i18n::t!("explorer.file_operation_failed", "error" => format!("{error:#}")),
            ),
            None,
            cx,
        );
    }

    /// ⌘Z（エクスプローラにフォーカスがある時だけ・H30）: 直前のファイル操作を 1 手戻す。
    /// 戻せない時（ゴミ箱に無い・戻し先に同名がある 等）は理由をトーストで出す。
    pub(crate) fn undo_file_operation(
        &mut self,
        _: &UndoFileOperation,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // 命名の入力中は何もしない（打ちかけの名前の裏でファイルが動くと驚く）。
        if self.explorer_naming(cx).is_some() {
            return;
        }
        let active = self.project_sessions.active;
        let Some(step) = self
            .project_sessions
            .slot_mut(active)
            .and_then(|slot| slot.explorer.history.pop())
        else {
            self.push_toast(
                SharedString::from(i18n::t!("explorer.undo_empty")),
                self.accent(),
                cx,
            );
            return;
        };
        // 戻すと消える・動くパス（作ったもの・動かした先）。開いているタブは先に閉じる
        // （旧パスへの保存でファイルが復活しないように・名前の変更と同じ流儀）。ただし未保存の
        // 変更があれば戻さない（取り消し 1 回で打った内容を失わせない）。
        let vanishing: Vec<PathBuf> = step
            .iter()
            .filter_map(|operation| match operation {
                FileOperation::Created { path } => Some(path.clone()),
                FileOperation::Moved { to, .. } => Some(to.clone()),
                FileOperation::Trashed { .. } => None,
            })
            .collect();
        let dirty = self.tabs.iter().find(|tab| {
            vanishing.iter().any(|path| tab.path.starts_with(path)) && tab.is_dirty(cx)
        });
        if let Some(tab) = dirty {
            let message = i18n::t!("explorer.undo_dirty", "name" => file_label(&tab.path));
            if let Some(slot) = self.project_sessions.slot_mut(active) {
                slot.explorer.history.record(step);
            }
            self.push_toast(SharedString::from(message), self.accent(), cx);
            return;
        }
        while let Some(index) = self
            .tabs
            .iter()
            .position(|tab| vanishing.iter().any(|path| tab.path.starts_with(path)))
        {
            self.close_tab_at(index, window, cx);
        }
        let operations = step.clone();
        self.run_file_operation(
            move |host| project::host_file_operations::undo_file_operations_on(host, &operations),
            move |workspace, result, window, cx| workspace.finish_undo(step, result, window, cx),
            window,
            cx,
        );
    }

    /// 取り消しの結果を反映する（戻った先を選び、結果をトーストで出す）。
    fn finish_undo(
        &mut self,
        step: Vec<FileOperation>,
        result: Result<(), project::file_operations::UndoError>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let active = self.project_sessions.active;
        let message = match &result {
            Ok(()) => undo_done_message(&step),
            Err(error) => {
                eprintln!("ファイル操作を取り消せない: {error}");
                undo_error_message(error)
            }
        };
        if result.is_ok() {
            // 戻った先を選択しておく（ツリーのどこに戻ったかが見える・まとめて戻した時は全部）。
            let restored: Vec<PathBuf> = step
                .iter()
                .filter_map(|operation| match operation {
                    FileOperation::Moved { from, .. } => Some(from.clone()),
                    FileOperation::Trashed { original, .. } => Some(original.clone()),
                    FileOperation::Created { .. } => None,
                })
                .collect();
            if let Some(slot) = self.project_sessions.slot_mut(active) {
                slot.explorer.selection.select_all(restored);
            }
        }
        self.refresh_active_explorer(cx);
        self.refresh_git_status(cx);
        self.push_toast(SharedString::from(message), self.accent(), cx);
        self.focus_explorer(window, cx);
        cx.notify();
    }

    pub(crate) fn toggle_dir(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        let active = self.project_sessions.active;
        if let Some(slot) = self.project_sessions.slot_mut(active) {
            if slot.explorer.expanded.contains(&path) {
                slot.explorer.expanded.remove(&path);
            } else {
                slot.explorer.expanded.insert(path);
            }
            self.refresh_active_explorer(cx);
            cx.notify();
        }
    }

    /// アクティブ project のツリーを組み直す（[`Self::refresh_explorer_for`]）。
    pub(crate) fn refresh_active_explorer(&mut self, cx: &mut Context<Self>) {
        let active = self.project_sessions.active;
        self.refresh_explorer_for(active, cx);
    }

    /// project `index` のエクスプローラのツリーを組み直す。
    ///
    /// local は同期（一瞬で終わる・既存の挙動とテストをそのまま保つ）。remote は
    /// ディレクトリ 1 つにつき SSH の往復になるので読み取りを背景へ出し、手元のキャッシュで
    /// 行だけ先に組み直す（折り畳みと既読フォルダの展開は即座に映る）。以前はここが
    /// UI スレッドで往復しており、sleep 復帰直後にフォルダを開くと再接続を待って固まっていた。
    /// 完了時は宛先そのもの（host id + root）と世代で照合し、古い結果や別 project の結果は捨てる。
    /// root すら読めない（接続が落ちている）ときは手元の表示を残す。
    pub(crate) fn refresh_explorer_for(&mut self, index: usize, cx: &mut Context<Self>) {
        let Some(slot) = self.project_sessions.projects.get_mut(index) else {
            return;
        };
        if !slot.worktree.is_remote() {
            slot.refresh();
            return;
        }
        let root = slot.worktree.root().to_path_buf();
        slot.explorer.rebuild_rows(&root);
        let host = slot.worktree.host().clone();
        let host_id = host.id().to_string();
        let ignore = slot.worktree.ignore_snapshot();
        let directories = slot.explorer.directories_to_read(&root);
        let generation = slot.explorer.begin_refresh();
        let read_root = root.clone();
        cx.spawn(async move |workspace, cx| {
            let listings = cx
                .background_executor()
                .spawn(async move {
                    project::read_listings_on(host.as_ref(), &read_root, &ignore, &directories)
                })
                .await;
            let listings = match listings {
                Ok(listings) => listings,
                Err(error) => {
                    eprintln!("エクスプローラを更新できない: {error:#}");
                    return;
                }
            };
            let _ = workspace.update(cx, |workspace, cx| {
                let Some(slot) = workspace.project_sessions.projects.get_mut(index) else {
                    return;
                };
                let same_destination =
                    slot.worktree.root() == root && slot.worktree.host().id() == host_id;
                if !same_destination || !slot.explorer.is_latest_refresh(generation) {
                    return;
                }
                slot.explorer.apply_listings(&root, listings);
                cx.notify();
            });
        })
        .detach();
    }

    /// エクスプローラの表示モードを切り替える（左下スイッチャー）。
    /// カラム表示は幅が要るので、狭ければ広げる（以後ユーザーがドラッグで調整）。
    pub(crate) fn set_explorer_view(&mut self, view: ExplorerView, cx: &mut Context<Self>) {
        // 複数の選択はツリーだけのもの。カラム・アイコンへ移る時は 1 件に戻す（見えない項目へ
        // ⌘⌫ が効かないように）。
        let active = self.project_sessions.active;
        if let Some(slot) = self.project_sessions.slot_mut(active) {
            slot.explorer.selection.collapse_to_primary();
        }
        self.explorer
            .update(cx, |explorer, cx| explorer.set_view(view, cx));
        if view == ExplorerView::Columns && self.chrome.explorer_width < 440.0 {
            self.chrome.explorer_width = 440.0;
        }
        cx.notify();
    }

    /// カラム/アイコン表示で `dir` に入る（現在フォルダを更新）。ブレッドクラムの上位階層クリックでも使う。
    /// **ルート外へ出た場合**（隣のリポジトリへ辿る）は、ツリー表示だと current_dir を反映できないので
    /// カラム表示（Finder 風）へ自動で切り替える（M5 受入: マウスだけで上へ辿る）。
    pub(crate) fn enter_dir(&mut self, dir: PathBuf, cx: &mut Context<Self>) {
        let outside = self
            .active_slot()
            .map(|slot| !dir.starts_with(slot.worktree.root()))
            .unwrap_or(false);
        let active = self.project_sessions.active;
        if let Some(slot) = self.project_sessions.slot_mut(active) {
            slot.explorer.current_dir = Some(dir.clone());
            slot.explorer.selection.select_only(dir);
        }
        self.refresh_active_explorer(cx);
        if outside && self.explorer_mode(cx) == ExplorerView::Tree {
            self.explorer.update(cx, |explorer, cx| {
                explorer.set_view(ExplorerView::Columns, cx)
            });
        }
        cx.notify();
    }

    /// エクスプローラの右クリックメニューを出す（対象・選んでいる全部に効く項目の対象・位置を記録）。
    pub(crate) fn show_context_menu(
        &mut self,
        path: PathBuf,
        is_dir: bool,
        targets: Vec<PathBuf>,
        position: Point<gpui::Pixels>,
        cx: &mut Context<Self>,
    ) {
        self.explorer.update(cx, |explorer, cx| {
            explorer.show_context_menu(
                ExplorerContextMenu {
                    path,
                    is_dir,
                    background: false,
                    position,
                    targets,
                },
                cx,
            )
        });
        cx.notify();
    }

    /// 余白の右クリックのメニューを出す（`dir` = そのビューの文脈フォルダ）。
    pub(crate) fn show_background_menu(
        &mut self,
        dir: PathBuf,
        position: Point<gpui::Pixels>,
        cx: &mut Context<Self>,
    ) {
        self.explorer.update(cx, |explorer, cx| {
            explorer.show_context_menu(
                ExplorerContextMenu {
                    path: dir,
                    is_dir: true,
                    background: true,
                    position,
                    targets: Vec::new(),
                },
                cx,
            )
        });
        cx.notify();
    }

    /// 行・セルの右クリック。外側の余白も右クリックを受ける（[`Self::right_click_background`]）ので、
    /// 伝播を止めて行のメニューを余白のメニューで上書きさせない。止めるとドックのフォーカス移動
    /// （メニューの「ゴミ箱に入れる」→ ⌘Z で戻す・H30）も届かないので、ここで移す。
    pub(crate) fn right_click_entry(
        &mut self,
        path: PathBuf,
        is_dir: bool,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        cx.stop_propagation();
        self.focus_explorer(window, cx);
        // メニューを開く前に、右クリックした項目を選ぶ（どの項目に対するメニューかが見える・
        // 2026-11-29 本人要望。以前は前に選んでいた項目が選ばれたままだった）。開きはしない
        // （Finder / VS Code と同じ）。ツリーで選んでいる行を右クリックした時は選択をそのままにし、
        // 複製・ゴミ箱などは選んでいる全部に効かせる（カラム・アイコンは従来どおり 1 件）。
        let in_tree = self.explorer_mode(cx) == ExplorerView::Tree;
        let active = self.project_sessions.active;
        let mut targets = vec![path.clone()];
        if let Some(slot) = self.project_sessions.slot_mut(active) {
            if in_tree && slot.explorer.selection.contains(&path) {
                targets = slot.explorer.selection.in_row_order(&slot.explorer.rows);
            } else {
                slot.explorer.selection.select_only(path.clone());
            }
        }
        self.show_context_menu(path, is_dir, targets, event.position, cx);
        cx.notify();
    }

    /// 余白（行の外）の右クリック = そのビューの文脈フォルダのメニュー。空のフォルダには行が
    /// 無いので、新規作成・Finder への入口はここだけになる（2026-10-05 本人要望）。
    pub(crate) fn right_click_background(
        &mut self,
        dir: PathBuf,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        cx.stop_propagation();
        self.focus_explorer(window, cx);
        self.show_background_menu(dir, event.position, cx);
    }

    /// 右クリックメニューを閉じる（外側クリック・アクション実行後）。
    // ── ツリーのファイル操作（M10。接続先も同じ操作・host_file_operations が手元と接続先を分ける） ──

    /// インライン命名を開始する（新規ファイル/フォルダ = base の中 or 横・リネーム = target の名前）。
    pub(crate) fn start_naming(
        &mut self,
        kind: NamingKind,
        base: PathBuf,
        is_dir: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (parent, target, initial) = match kind {
            NamingKind::Rename => {
                let parent = base
                    .parent()
                    .map(Path::to_path_buf)
                    .unwrap_or_else(|| base.clone());
                let name = base
                    .file_name()
                    .map(|name| name.to_string_lossy().to_string())
                    .unwrap_or_default();
                (parent, Some(base), name)
            }
            _ => {
                let parent = if is_dir {
                    base
                } else {
                    base.parent().map(Path::to_path_buf).unwrap_or(base)
                };
                (parent, None, String::new())
            }
        };
        // 親フォルダを展開しておく（入力行が見えるように）。カラム/アイコンは見ているフォルダの中に
        // しか入力を出せないので、新規は作る場所へ入ってから名前を打つ（Finder の新規フォルダと同じ）。
        let enter_parent =
            kind != NamingKind::Rename && self.explorer_mode(cx) != ExplorerView::Tree;
        let active = self.project_sessions.active;
        if let Some(slot) = self.project_sessions.slot_mut(active) {
            slot.explorer.expanded.insert(parent.clone());
            if enter_parent {
                slot.explorer.current_dir = Some(parent.clone());
            }
        }
        self.refresh_active_explorer(cx);
        // 入力欄は IME・キャレット移動・選択の効く 1 行のエディタ（Enter = 確定・Esc は入力欄の外枠で
        // 取り消す）。名前の変更は拡張子を除いた部分を選んで始める（Finder / VS Code と同じ・フォルダは全体）。
        let accent = self.accent();
        let selection = rename_selection(&initial, is_dir || kind == NamingKind::NewDir);
        let input = cx.new(|cx| {
            let mut view = EditorView::plain(self.theme.clone(), accent, true, cx);
            // ツリーの行（23px）に収まる大きさ（行高は文字の大きさに比例する）。
            view.set_typography(NAMING_FONT_SIZE, 4, cx);
            view.set_plain_text(&initial, cx);
            view.select_byte_range(selection, cx);
            view
        });
        cx.subscribe_in(&input, window, |workspace, _input, event, window, cx| match event {
            ComposerEvent::Submit => workspace.confirm_naming(window, cx),
            // 長い名前で折り返した＝入力欄を下へ伸ばす（高さは描き直しの時に読む）。
            ComposerEvent::ContentHeightChanged => cx.notify(),
        })
        .detach();
        // 打つたびにツリーを描き直す（入力欄の幅とアイコン表示のアイコンが、打っている名前に追従する）。
        cx.observe(&input, |_workspace, _input, cx| cx.notify()).detach();
        let focus = input.read(cx).focus_handle(cx);
        window.focus(&focus, cx);
        // ほかの行を押した・エディタへ移ったなど、入力欄からフォーカスが外れたら Enter と同じく確定する
        // （2026-11-29 本人要望・Finder / VS Code と同じ）。空のままなら作らずに閉じる（`confirm_naming`）。
        self.chrome.explorer_naming_blur = Some(cx.on_blur(&focus, window, |workspace, window, cx| {
            workspace.confirm_naming(window, cx)
        }));
        self.chrome.explorer_naming_input = Some(input);
        self.explorer.update(cx, |explorer, cx| {
            explorer.set_naming(
                ExplorerNaming {
                    kind,
                    parent,
                    target,
                    value: initial,
                    focus,
                },
                cx,
            )
        });
        self.reveal_naming_row(cx);
        self.hide_context_menu(cx);
        cx.notify();
    }

    /// 命名の入力行をツリーの見える位置へ寄せる。ツリーは見えている行しか描かないので、
    /// 画面外のフォルダで「新規ファイル」を選ぶと入力行が描かれないまま打つことになる。
    fn reveal_naming_row(&mut self, cx: &mut Context<Self>) {
        let Some(naming) = self.explorer_naming(cx) else {
            return;
        };
        let Some(slot) = self.active_slot() else {
            return;
        };
        let display_rows = explorer::tree_display_rows(
            &slot.explorer.rows,
            Some(naming.placement()),
            slot.worktree.root(),
        );
        if let Some(index) = display_rows
            .iter()
            .position(|row| matches!(row, explorer::TreeDisplayRow::Naming { .. }))
        {
            self.chrome
                .explorer_scroll
                .scroll_to_item(index, gpui::ScrollStrategy::Nearest);
        }
    }

    /// インライン命名の確定（Enter）。作成/リネームを実行してツリーを更新する。
    pub(crate) fn confirm_naming(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let typed = self.naming_text(cx);
        self.chrome.explorer_naming_input = None;
        // 確定の後でフォーカスが動いても、もう一度確定しない（ここで購読ごと外す）。
        self.chrome.explorer_naming_blur = None;
        let Some(naming) = self
            .explorer
            .update(cx, |explorer, cx| explorer.take_naming(cx))
        else {
            return;
        };
        // 1 行目だけ（入力欄は ⇧⏎ や複数行の貼り付けで改行を持てる。名前に改行は入れない）。
        let typed = typed.unwrap_or(naming.value.clone());
        let name = typed.lines().next().unwrap_or("").trim();
        if name.is_empty() || name.contains('/') {
            eprintln!("名前が不正: {name:?}");
            cx.notify();
            return;
        }
        let destination = self.join_in_active_host(&naming.parent, name);
        // 名前を変えずに確定した（Enter・ほかを押して外れた）＝何もしない。そのまま渡すと「移す先が既に
        // ある」で失敗の知らせが出る。
        if naming.kind == NamingKind::Rename && naming.target.as_ref() == Some(&destination) {
            cx.notify();
            return;
        }
        if let (NamingKind::Rename, Some(target)) = (naming.kind, &naming.target) {
            // 開いているタブはリネーム前に閉じる（旧パスへの保存＝ファイル復活を防ぐ・v1）。
            if let Some(index) = self.tabs.iter().position(|tab| &tab.path == target) {
                self.close_tab_at(index, window, cx);
            }
        }
        let kind = naming.kind;
        let target = naming.target.clone();
        let work_destination = destination.clone();
        self.run_file_operation(
            move |host| {
                use project::host_file_operations as operations;
                match (kind, &target) {
                    (NamingKind::NewFile, _) => operations::create_file_on(host, &work_destination),
                    (NamingKind::NewDir, _) => operations::create_dir_on(host, &work_destination),
                    (NamingKind::Rename, Some(target)) => {
                        operations::rename_on(host, target, &work_destination)
                    }
                    (NamingKind::Rename, None) => Ok(()),
                }
            },
            move |workspace, result, window, cx| {
                workspace.finish_naming(naming, destination, result, window, cx)
            },
            window,
            cx,
        );
    }

    /// 命名で作った・名前を変えたものを反映する（取り消しの履歴・選択・新規ファイルを開く）。
    fn finish_naming(
        &mut self,
        naming: ExplorerNaming,
        destination: PathBuf,
        result: anyhow::Result<()>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match result {
            Ok(()) => {
                let operation = match (naming.kind, naming.target) {
                    (NamingKind::Rename, Some(target)) => FileOperation::Moved {
                        from: target,
                        to: destination.clone(),
                    },
                    _ => FileOperation::Created {
                        path: destination.clone(),
                    },
                };
                self.record_file_operations(vec![operation]);
                if naming.kind == NamingKind::NewFile {
                    self.open_file(destination.clone(), window, cx);
                } else {
                    // 名前の変更・新規フォルダの直後に ⌘Z で戻せるよう、フォーカスはツリーに残す。
                    self.focus_explorer(window, cx);
                }
                let active = self.project_sessions.active;
                if let Some(slot) = self.project_sessions.slot_mut(active) {
                    slot.explorer.selection.select_only(destination);
                }
                self.refresh_active_explorer(cx);
                self.refresh_git_status(cx);
            }
            Err(error) => self.report_file_operation_failure(&error, cx),
        }
        cx.notify();
    }

    /// アクティブ project の host の流儀で `parent` の下に `name` をつなぐ（接続先は Windows からでも
    /// `/`。`PathBuf::join` の `\` が混ざると、ツリーの選択や開いたタブのパスと一致しない）。
    fn join_in_active_host(&self, parent: &Path, name: &str) -> PathBuf {
        let remote = self
            .active_worktree()
            .is_some_and(|worktree| worktree.host().is_remote());
        if remote && cfg!(windows) {
            let parent = parent.to_string_lossy().replace('\\', "/");
            PathBuf::from(format!("{}/{name}", parent.trim_end_matches('/')))
        } else {
            parent.join(name)
        }
    }

    /// インライン命名の中止（Esc・外側クリック）。
    pub(crate) fn cancel_naming(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // 先に「外れたら確定」を外す（下でフォーカスをエディタへ戻すと、取り消しが確定になってしまう）。
        self.chrome.explorer_naming_blur = None;
        self.chrome.explorer_naming_input = None;
        let naming = self
            .explorer
            .update(cx, |explorer, cx| explorer.take_naming(cx));
        if naming.is_some() {
            match self.active_editor() {
                Some(editor) => {
                    let handle = editor.read(cx).focus_handle(cx);
                    window.focus(&handle, cx);
                }
                None => window.focus(&self.focus_handle, cx),
            }
            cx.notify();
        }
    }

    /// 命名の入力欄に今入っている文字（入力欄が無ければ `None`）。
    pub(crate) fn naming_text(&self, cx: &App) -> Option<String> {
        self.chrome
            .explorer_naming_input
            .as_ref()
            .map(|input| input.read(cx).plain_text())
    }

    /// 命名の入力欄の中身を置き換える（キャレットは末尾）。開発用のフックと試験が、打った代わりに使う。
    pub(crate) fn set_naming_text(&mut self, text: &str, cx: &mut Context<Self>) {
        if let Some(input) = self.chrome.explorer_naming_input.clone() {
            input.update(cx, |input, cx| input.set_plain_text(text, cx));
        }
        let value = text.to_string();
        self.explorer
            .update(cx, |explorer, cx| explorer.update_naming(|naming| naming.value = value, cx));
    }

    /// 命名の入力欄の外枠で受けるキー。Esc = 取り消し（Enter は入力欄の `Submit` で確定）。
    /// 外のエクスプローラの Esc（作業面へ戻る）へは渡さない。
    pub(crate) fn on_naming_key_down(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if event.keystroke.key == "escape" && !event.keystroke.modifiers.modified() {
            self.cancel_naming(window, cx);
            cx.stop_propagation();
        }
    }

    /// エクスプローラ内 D&D 移動（Finder 風・M10 local のみ）: `source` を `target_dir` の中へ。
    /// 同じ親への drop・自分自身/配下への drop は no-op。上書きはしない（`rename_local` と同じ拒否）。
    pub(crate) fn move_entry_by_drop(
        &mut self,
        source: PathBuf,
        target_dir: PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if target_dir.starts_with(&source) || source.parent() == Some(target_dir.as_path()) {
            return;
        }
        let Some(name) = source.file_name().map(|name| name.to_os_string()) else {
            return;
        };
        let destination = target_dir.join(name);
        // 上書き拒否はタブを閉じる**前**に（rename_local も拒否するが、先に閉じると失敗時にタブだけ失う）。
        if destination.exists() {
            self.push_toast(
                SharedString::from(i18n::t!("explorer.drop_exists")),
                self.accent(),
                cx,
            );
            return;
        }
        // 移動対象（フォルダなら配下ごと）の開いているタブは先に閉じる（旧パスへの保存＝復活防止・rename と同じ流儀）。
        while let Some(index) = self
            .tabs
            .iter()
            .position(|tab| tab.path.starts_with(&source))
        {
            self.close_tab_at(index, window, cx);
        }
        match project::rename_local(&source, &destination) {
            Ok(()) => {
                self.record_file_operations(vec![FileOperation::Moved {
                    from: source,
                    to: destination.clone(),
                }]);
                let active = self.project_sessions.active;
                if let Some(slot) = self.project_sessions.slot_mut(active) {
                    slot.explorer.selection.select_only(destination);
                }
                self.refresh_active_explorer(cx);
                self.refresh_git_status(cx);
            }
            Err(error) => {
                self.push_toast(SharedString::from(format!("{error:#}")), self.accent(), cx)
            }
        }
        cx.notify();
    }

    /// Finder からの D&D（`ExternalPaths`）: 落とされたパスを `target_dir` の中へ**コピー**する
    /// （元は動かさない安全側・VSCode と同じ）。既にそこに居るパスと、フォルダを自分の配下へ
    /// 落とす形は no-op。同名は上書きせず toast で断る（複数落とした場合は最初のエラーだけ出す）。
    pub(crate) fn copy_external_paths_by_drop(
        &mut self,
        sources: &[PathBuf],
        target_dir: PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let sources: Vec<PathBuf> = sources
            .iter()
            .filter(|source| {
                source.parent() != Some(target_dir.as_path()) && !target_dir.starts_with(source)
            })
            .cloned()
            .collect();
        if sources.is_empty() {
            return;
        }
        // コピーは背景で（大きなフォルダを落としても画面を止めない・`run_file_operation`）。
        self.run_file_operation(
            move |_host| {
                sources
                    .iter()
                    .map(|source| project::copy_into_local(source, &target_dir))
                    .collect::<Vec<_>>()
            },
            |workspace, results, _window, cx| workspace.finish_external_drop(results, cx),
            window,
            cx,
        );
    }

    /// Finder からのドロップでコピーした結果を反映する（1 回のドロップ = 1 手・最後の 1 件を選ぶ）。
    fn finish_external_drop(
        &mut self,
        results: Vec<anyhow::Result<PathBuf>>,
        cx: &mut Context<Self>,
    ) {
        let mut copied = Vec::new();
        let mut first_error = None;
        for result in results {
            match result {
                Ok(destination) => copied.push(destination),
                Err(error) => first_error = first_error.or(Some(error)),
            }
        }
        // 1 回のドロップ = 1 手（⌘Z でまとめて戻る）。
        self.record_file_operations(
            copied
                .iter()
                .map(|path| FileOperation::Created { path: path.clone() })
                .collect(),
        );
        if let Some(destination) = copied.pop() {
            let active = self.project_sessions.active;
            if let Some(slot) = self.project_sessions.slot_mut(active) {
                slot.explorer.selection.select_only(destination);
            }
            self.refresh_active_explorer(cx);
            self.refresh_git_status(cx);
        }
        if let Some(error) = first_error {
            self.push_toast(SharedString::from(format!("{error:#}")), self.accent(), cx);
        }
        cx.notify();
    }

    /// 複製（`name copy.ext`）→ ツリー更新。複数を選んでいれば全部（フォルダの中のものはフォルダごと）
    /// を複製して 1 手として積み（⌘Z で全部戻る）、できた複製を選ぶ。
    pub(crate) fn duplicate_entries(
        &mut self,
        paths: Vec<PathBuf>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.hide_context_menu(cx);
        let paths = explorer::top_level_paths(&paths);
        if paths.is_empty() {
            return;
        }
        self.run_file_operation(
            move |host| {
                paths
                    .iter()
                    .map(|path| project::host_file_operations::duplicate_on(host, path))
                    .collect::<Vec<_>>()
            },
            |workspace, results, _window, cx| workspace.finish_duplicate(results, cx),
            window,
            cx,
        );
    }

    fn finish_duplicate(&mut self, results: Vec<anyhow::Result<PathBuf>>, cx: &mut Context<Self>) {
        let mut copies = Vec::new();
        let mut first_error = None;
        for result in results {
            match result {
                Ok(copy) => copies.push(copy),
                Err(error) => first_error = first_error.or(Some(error)),
            }
        }
        if !copies.is_empty() {
            self.record_file_operations(
                copies
                    .iter()
                    .map(|copy| FileOperation::Created { path: copy.clone() })
                    .collect(),
            );
            let active = self.project_sessions.active;
            if let Some(slot) = self.project_sessions.slot_mut(active) {
                slot.explorer.selection.select_all(copies);
            }
            self.refresh_active_explorer(cx);
            self.refresh_git_status(cx);
        }
        if let Some(error) = first_error {
            self.report_file_operation_failure(&error, cx);
        }
        cx.notify();
    }

    /// `path` がフォルダか（読んであるフォルダの中身から引く・分からなければ false）。
    fn explorer_entry_is_dir(&self, path: &Path) -> bool {
        let Some(slot) = self.active_slot() else {
            return false;
        };
        if let Some(row) = slot.explorer.rows.iter().find(|row| row.path == path) {
            return row.is_dir;
        }
        path.parent().is_some_and(|parent| {
            slot.listed_dir(parent)
                .iter()
                .any(|entry| entry.path == path && entry.is_dir)
        })
    }

    /// 開いているタブのうち、`paths`（フォルダなら中身も）を開いているものを閉じる（旧パスへの保存で
    /// ファイルが復活しないように）。端末のタブは触らない。
    fn close_tabs_under(&mut self, paths: &[PathBuf], window: &mut Window, cx: &mut Context<Self>) {
        let indices: Vec<usize> = self
            .tabs
            .iter()
            .enumerate()
            .filter(|(_, tab)| {
                tab.terminal().is_none() && paths.iter().any(|path| tab.path.starts_with(path))
            })
            .map(|(index, _)| index)
            .collect();
        if !indices.is_empty() {
            self.close_tabs_asking(indices, window, cx);
        }
    }

    /// 右クリック「ゴミ箱に入れる」（手元）/「完全に削除…」（接続先）・⌘⌫ / Delete。手元はその場で
    /// OS のゴミ箱へ（⌘Z で戻せるので聞かない・複数でも 1 手）。接続先はゴミ箱を使わず完全に消すので、
    /// 件数と名前を出して確かめる。選んだフォルダの中にあるものはフォルダごと扱う。
    pub(crate) fn trash_entries(
        &mut self,
        paths: Vec<PathBuf>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.hide_context_menu(cx);
        let paths = explorer::top_level_paths(&paths);
        if paths.is_empty() {
            return;
        }
        let Some(worktree) = self.active_worktree() else {
            return;
        };
        if worktree.is_remote() {
            let project_index = self.project_sessions.active;
            let any_dir = paths.iter().any(|path| self.explorer_entry_is_dir(path));
            self.explorer.update(cx, |explorer, cx| {
                explorer.set_delete_confirm(
                    Some(explorer::DeleteConfirm {
                        paths,
                        any_dir,
                        project_index,
                    }),
                    cx,
                )
            });
            cx.notify();
            return;
        }
        self.close_tabs_under(&paths, window, cx);
        let work_paths = paths.clone();
        self.run_file_operation(
            move |_host| {
                work_paths
                    .iter()
                    .map(|path| project::move_to_trash_local(path))
                    .collect::<Vec<_>>()
            },
            move |workspace, results, _window, cx| workspace.finish_trash(paths, results, cx),
            window,
            cx,
        );
    }

    pub(crate) fn cancel_delete(&mut self, cx: &mut Context<Self>) {
        self.explorer
            .update(cx, |explorer, cx| explorer.set_delete_confirm(None, cx));
        cx.notify();
    }

    /// 確認の「完全に削除」: 接続先で中身ごと消す（取り消しの履歴には積まない＝戻せない）。
    /// 確認を出した後に別の project へ移っていたら消さない（別の接続先の同じパスを消さない）。
    pub(crate) fn confirm_delete(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(confirm) = self.explorer.read(cx).delete_confirm() else {
            return;
        };
        self.cancel_delete(cx);
        // project の根そのもの・根の外は消さない（並びが変わって添字が別の project を指した時も外れる）。
        let still_here = self.active_worktree().is_some_and(|worktree| {
            worktree.is_remote()
                && confirm
                    .paths
                    .iter()
                    .all(|path| path.starts_with(worktree.root()) && path != worktree.root())
        });
        if confirm.project_index != self.project_sessions.active || !still_here {
            return;
        }
        let paths = confirm.paths;
        // 消すもの（フォルダなら配下ごと）の開いているタブは先に閉じる（旧パスへの保存で復活させない）。
        self.close_tabs_under(&paths, window, cx);
        let work_paths = paths.clone();
        self.run_file_operation(
            move |host| {
                work_paths
                    .iter()
                    .map(|path| project::host_file_operations::delete_permanently_on(host, path))
                    .collect::<Vec<_>>()
            },
            move |workspace, results, _window, cx| workspace.finish_delete(results, cx),
            window,
            cx,
        );
    }

    fn finish_delete(&mut self, results: Vec<anyhow::Result<()>>, cx: &mut Context<Self>) {
        let mut first_error = None;
        let mut any_deleted = false;
        for result in results {
            match result {
                Ok(()) => any_deleted = true,
                Err(error) => first_error = first_error.or(Some(error)),
            }
        }
        if any_deleted {
            // 消した後は選択を解除する（消したものの中を選んだままにしない）。
            let active = self.project_sessions.active;
            if let Some(slot) = self.project_sessions.slot_mut(active) {
                slot.explorer.selection.clear();
            }
            self.refresh_active_explorer(cx);
            self.refresh_git_status(cx);
        }
        if let Some(error) = first_error {
            self.report_file_operation_failure(&error, cx);
        }
        cx.notify();
    }

    /// ゴミ箱に入れた結果を反映する（取り消しの履歴 = 入れられた全部で 1 手・選択の解除・ツリー）。
    fn finish_trash(
        &mut self,
        paths: Vec<PathBuf>,
        results: Vec<anyhow::Result<Option<PathBuf>>>,
        cx: &mut Context<Self>,
    ) {
        let mut operations = Vec::new();
        let mut first_error = None;
        for (path, result) in paths.into_iter().zip(results) {
            match result {
                // ゴミ箱の中の場所を覚えておく（⌘Z で戻す。分からなければ戻せないと出す）。
                Ok(trashed) => operations.push(FileOperation::Trashed {
                    original: path,
                    trashed,
                }),
                Err(error) => first_error = first_error.or(Some(error)),
            }
        }
        if !operations.is_empty() {
            self.record_file_operations(operations);
            let active = self.project_sessions.active;
            if let Some(slot) = self.project_sessions.slot_mut(active) {
                slot.explorer.selection.clear();
            }
            self.refresh_active_explorer(cx);
            self.refresh_git_status(cx);
        }
        // 以前はコンソールに書くだけで、押しても何も起きないように見えた（Windows に実装が
        // 無かった時・2026-11-28）。失敗は必ず画面で知らせる。
        if let Some(error) = first_error {
            self.push_failure_toast(
                SharedString::from(i18n::t!("explorer.trash_failed", "error" => format!("{error:#}"))),
                None,
                cx,
            );
        }
        cx.notify();
    }

    /// 右クリック「ステージ」（D16）: `git add -- <path>` を背景で（複数なら順に）。失敗はトーストで出す。
    pub(crate) fn stage_from_explorer(&mut self, paths: Vec<PathBuf>, cx: &mut Context<Self>) {
        self.hide_context_menu(cx);
        let Some(worktree) = self.active_worktree() else {
            return;
        };
        let host = worktree.host().clone();
        let root = worktree.root().to_path_buf();
        cx.spawn(async move |workspace, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    paths
                        .iter()
                        .try_for_each(|path| project::stage_path_on(host.as_ref(), &root, path))
                })
                .await;
            let updated = workspace.update(cx, |workspace, cx| {
                if let Err(error) = result {
                    workspace.push_toast(
                        SharedString::from(format!("{error:#}")),
                        workspace.accent(),
                        cx,
                    );
                }
                workspace.refresh_git_status(cx);
                cx.notify();
            });
            if let Err(error) = updated {
                eprintln!("ステージの後始末ができない: {error:#}");
            }
        })
        .detach();
    }

    /// 右クリック「変更を破棄…」: 取り消せない操作なので、確認を出してから行う（複数なら 1 回で聞く）。
    pub(crate) fn ask_discard(
        &mut self,
        items: Vec<(PathBuf, StatusKind)>,
        cx: &mut Context<Self>,
    ) {
        self.hide_context_menu(cx);
        if items.is_empty() {
            return;
        }
        self.explorer.update(cx, |explorer, cx| {
            explorer.set_discard_confirm(Some(explorer::DiscardConfirm { items }), cx)
        });
        cx.notify();
    }

    pub(crate) fn cancel_discard(&mut self, cx: &mut Context<Self>) {
        self.explorer
            .update(cx, |explorer, cx| explorer.set_discard_confirm(None, cx));
        cx.notify();
    }

    /// 確認の「破棄する」: HEAD の内容へ戻す（`git restore`・背景）。git に戻す先が無いファイル
    /// （未追跡・add しただけ）はゴミ箱へ入れ、エクスプローラの ⌘Z で戻せる形にしておく
    /// （複数でも 1 手）。
    pub(crate) fn confirm_discard(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(confirm) = self.explorer.read(cx).discard_confirm() else {
            return;
        };
        self.cancel_discard(cx);
        let Some(worktree) = self.active_worktree() else {
            return;
        };
        let host = worktree.host().clone();
        let root = worktree.root().to_path_buf();
        let is_local = !worktree.is_remote();
        let Some(handle) = window.window_handle().downcast::<Workspace>() else {
            return;
        };
        let paths: Vec<PathBuf> = confirm.items.into_iter().map(|(path, _)| path).collect();
        cx.spawn(async move |_workspace, cx| {
            let git_paths = paths.clone();
            let results = cx
                .background_executor()
                .spawn(async move {
                    git_paths
                        .iter()
                        .map(|path| project::discard_path_on(host.as_ref(), &root, path))
                        .collect::<Vec<_>>()
                })
                .await;
            let updated = handle.update(cx, |workspace, window, cx| {
                workspace.finish_discard(paths, is_local, results, window, cx)
            });
            if let Err(error) = updated {
                eprintln!("変更の破棄の後始末ができない: {error:#}");
            }
        })
        .detach();
    }

    fn finish_discard(
        &mut self,
        paths: Vec<PathBuf>,
        is_local: bool,
        results: Vec<anyhow::Result<project::DiscardOutcome>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let mut to_trash = Vec::new();
        let mut first_error = None;
        let mut untracked_remote = false;
        for (path, result) in paths.into_iter().zip(results) {
            match result {
                Ok(project::DiscardOutcome::Restored) => {}
                Ok(project::DiscardOutcome::Untracked) if !is_local => untracked_remote = true,
                // add しただけで作業ツリーに無い（消した後）なら片付けるものが無い。
                Ok(project::DiscardOutcome::Untracked) if path.symlink_metadata().is_err() => {}
                Ok(project::DiscardOutcome::Untracked) => to_trash.push(path),
                Err(error) => first_error = first_error.or(Some(error)),
            }
        }
        if untracked_remote {
            self.push_toast(
                SharedString::from(i18n::t!("explorer.discard_untracked_remote")),
                self.accent(),
                cx,
            );
        }
        if let Some(error) = first_error {
            self.push_toast(SharedString::from(format!("{error:#}")), self.accent(), cx)
        }
        if !to_trash.is_empty() {
            // 片付け（ゴミ箱へ）も背景で（`run_file_operation`・UI スレッドでゴミ箱を待たない）。
            self.close_tabs_under(&to_trash, window, cx);
            let work_paths = to_trash.clone();
            self.run_file_operation(
                move |_host| {
                    work_paths
                        .iter()
                        .map(|path| project::move_to_trash_local(path))
                        .collect::<Vec<_>>()
                },
                move |workspace, results, _window, cx| {
                    workspace.finish_discard_trash(to_trash, results, cx)
                },
                window,
                cx,
            );
        }
        self.refresh_active_explorer(cx);
        self.refresh_git_status(cx);
        cx.notify();
    }

    /// 破棄で片付けた（ゴミ箱へ入れた）結果を反映する（取り消しの履歴・失敗の知らせ・ツリー）。
    fn finish_discard_trash(
        &mut self,
        paths: Vec<PathBuf>,
        results: Vec<anyhow::Result<Option<PathBuf>>>,
        cx: &mut Context<Self>,
    ) {
        let mut operations = Vec::new();
        let mut first_error = None;
        for (path, result) in paths.into_iter().zip(results) {
            match result {
                Ok(trashed) => operations.push(FileOperation::Trashed {
                    original: path,
                    trashed,
                }),
                Err(error) => first_error = first_error.or(Some(error)),
            }
        }
        if !operations.is_empty() {
            self.record_file_operations(operations);
        }
        if let Some(error) = first_error {
            self.push_toast(SharedString::from(format!("{error:#}")), self.accent(), cx)
        }
        self.refresh_active_explorer(cx);
        self.refresh_git_status(cx);
        cx.notify();
    }

    pub(crate) fn hide_context_menu(&mut self, cx: &mut Context<Self>) {
        self.explorer
            .update(cx, |explorer, cx| explorer.hide_context_menu(cx));
    }

    /// フォルダを**新規ウィンドウ**でプロジェクトとして開く（ウィンドウモデルの核）。
    /// レール ＋: ネイティブのフォルダ選択ダイアログ → 選んだフォルダを**このウィンドウのレールへ追加**。
    pub(crate) fn add_project_via_dialog(&mut self, cx: &mut Context<Self>) {
        // 多重起動ガード: 既にダイアログが出ていれば無視（＋連打で Finder を何枚も開かない）。
        if self.overlays.add_project_dialog_open {
            return;
        }
        self.overlays.add_project_dialog_open = true;
        let receiver = cx.prompt_for_paths(gpui::PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some(SharedString::from(i18n::t!("rail.add_prompt"))),
        });
        cx.spawn(async move |workspace, cx| {
            let result = receiver.await;
            // 成功・キャンセル・失敗の全経路でフラグを戻す（早期 return で戻し忘れない）。
            let _ = workspace.update(cx, |workspace, cx| {
                workspace.overlays.add_project_dialog_open = false;
                if let Ok(Ok(Some(paths))) = result {
                    if let Some(path) = paths.into_iter().next() {
                        workspace.add_project_slot(path, cx);
                    }
                }
            });
        })
        .detach();
    }

    /// 「最近のプロジェクト」に記録する（「＋」統一オープンの「最近」用）。home（ブラウズ入口）は
    /// 残さない。local と remote で別テーブル（remote の host key は display_name から復元し、
    /// `connect_ssh_and_open` が記録するキー "user@host"/alias と一致させる）。
    pub(crate) fn record_recent_project(&self, host: &dyn Host, path: &Path, cx: &App) {
        // ローカルは OS の最近リストにも載せる（Dock 右クリック等・M13 メニューバー連携）。
        if !host.is_remote() {
            cx.add_recent_document(path);
        }
        let Some(storage) = self.persistence.storage.as_ref() else {
            return;
        };
        let path_str = path.to_string_lossy().to_string();
        if path_str.is_empty() || path_str == "/" {
            return; // home/ブラウズ入口は「最近」に残さない（home≠プロジェクト）
        }
        let name = path
            .file_name()
            .map(|component| component.to_string_lossy().to_string())
            .filter(|component| !component.is_empty())
            .unwrap_or_else(|| path_str.clone());
        if host.is_remote() {
            let host_key = host_scope_key(host);
            let _ = storage.record_remote_project(&host_key, &path_str, &name);
        } else {
            let _ = storage.record_local_project(&path_str, &name);
        }
    }

    /// フォルダをレールの新しいプロジェクト slot として足す（既にあれば切替のみ）。
    /// ＋ ダイアログ経由: ローカルフォルダをレールへ追加（既にあれば切替のみ）。「最近」にも記録。
    pub(crate) fn add_project_slot(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        let host: Arc<dyn Host> = host::LocalHost::shared();
        self.record_recent_project(host.as_ref(), &path, cx);
        self.open_folder_in_rail(host, path, None, cx);
    }

    /// Finder「このアプリケーションで開く」/ Dock の最近リスト / Dock アイコンへの D&D から
    /// 届いたパスを開く（main の `cx.on_open_urls` → チャネル経由。CFBundleDocumentTypes とセット・M13）。
    /// フォルダ = レールへ追加して切替（`add_project_slot`）・ファイル = アクティブプロジェクトで開く。
    /// プロジェクト未オープンで単一ファイルが来たら、親フォルダをプロジェクトとして開いてから開く。
    pub fn open_external_paths(
        &mut self,
        paths: Vec<PathBuf>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        for path in paths {
            if path.is_dir() {
                self.add_project_slot(path, cx);
                // 外部 open は Window を持っている。隠れた窓では次の描画が来ないため、
                // レール追加が予約した切替をここで完了させる。
                if let Some(index) = self.overlays.pending_project_switch.take() {
                    self.switch_project(index, window, cx);
                }
                continue;
            }
            if self.project_sessions.projects.is_empty() {
                if let Some(parent) = path.parent() {
                    self.add_project_slot(parent.to_path_buf(), cx);
                }
            }
            self.open_file_then(path, window, cx, |_, _| {});
        }
    }

    /// フォルダを**このウィンドウのレール**に開く（既にあれば切替のみ）。新窓は作らない
    /// — ブランチ/worktree の既定導線（新窓はレール右クリック→「新しいウィンドウで開く」の明示操作・M10-2）。
    /// `branch` を渡すと「リンク worktree タブ」として記録し、右クリックの worktree/ブランチ削除を出す。
    /// 同じリポジトリの別ブランチは identity 色が親と衝突しがち → 使用中でない色に倒して方向感覚を保つ。
    pub(crate) fn open_folder_in_rail(
        &mut self,
        host: Arc<dyn Host>,
        path: PathBuf,
        branch: Option<String>,
        cx: &mut Context<Self>,
    ) {
        if self.switch_to_open_root(&path, cx) {
            return;
        }
        // local は往復が無いので同期（gitignore もその場で読む）。
        if !host.is_remote() {
            match Worktree::with_host(host, &path) {
                Ok(worktree) => {
                    let task_space = TaskSpace::for_worktree(&worktree, branch.as_deref());
                    self.add_worktree_to_rail(worktree, task_space, branch, cx);
                }
                Err(error) => {
                    self.push_toast(SharedString::from(format!("{error:#}")), self.accent(), cx)
                }
            }
            return;
        }
        // remote は `with_host`（canonicalize / metadata / .gitignore）と git の問い合わせ
        // （repository_id / HEAD / ブランチ）で RTT×7 になる。再接続が要る場面ではその全部を
        // 待つことになるので背景へ。`Worktree` は Rc を持たないので background から返せる。
        let branch_for_task = branch.clone();
        cx.spawn(async move |workspace, cx| {
            let opened = cx
                .background_executor()
                .spawn(async move {
                    let worktree = Worktree::with_host(host, &path)?;
                    let task_space = TaskSpace::for_worktree(&worktree, branch_for_task.as_deref());
                    Ok::<_, anyhow::Error>((worktree, task_space))
                })
                .await;
            let _ = workspace.update(cx, |workspace, cx| match opened {
                Ok((worktree, task_space)) => {
                    // 読んでいる間に同じ root が別経路で載っていたら切替だけ。
                    if workspace.switch_to_open_root(worktree.root(), cx) {
                        return;
                    }
                    workspace.add_worktree_to_rail(worktree, task_space, branch, cx);
                }
                Err(error) => workspace.push_toast(
                    SharedString::from(format!("{error:#}")),
                    workspace.accent(),
                    cx,
                ),
            });
        })
        .detach();
    }

    /// `root` が既にレールにあれば切替を予約して true。
    fn switch_to_open_root(&mut self, root: &Path, cx: &mut Context<Self>) -> bool {
        let Some(index) = self
            .project_sessions
            .projects
            .iter()
            .position(|slot| slot.worktree.root() == root)
        else {
            return false;
        };
        self.overlays.pending_project_switch = Some(index);
        cx.notify();
        true
    }

    /// 開けた worktree をレールの slot にする（`open_folder_in_rail` の後半。host への
    /// 問い合わせは済んでいる前提＝ここは UI スレッドで完結する）。
    pub(super) fn add_worktree_to_rail(
        &mut self,
        worktree: Worktree,
        mut task_space_preview: TaskSpace,
        branch: Option<String>,
        cx: &mut Context<Self>,
    ) {
        // Fleet の「取り込む」で開いた worktree は、ブランチ名に関係なく Task にする（O21）。
        let canonical =
            |path: &Path| paths::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
        let root = canonical(worktree.root());
        let adopted = self
            .chrome
            .adopt_as_task
            .iter()
            .find(|path| canonical(path) == root)
            .cloned();
        if let Some(path) = &adopted {
            self.chrome.adopt_as_task.remove(path);
            task_space_preview.kind = SpaceKind::Task;
            if task_space_preview.base_oid.is_none() {
                task_space_preview.base_oid = task_space_preview.head_oid.clone();
            }
        }
        // リモートの `.necoder` はリモート側にあるので読まない（同名のローカルパスを拾わない）。
        let identity = if worktree.is_remote() {
            ProjectIdentity::default()
        } else {
            read_project_identity(worktree.root())
        };
        // 色モデル（2026-07-24 ユーザー確定）: **workspace（リポジトリ）で 1 色・スレッド（ACP）で 1 色**。
        // Task worktree は親リポジトリの色を継承する（worktree ごとに色を変えない＝方向感覚を守る）。
        let inherited = (!task_space_preview.is_integration())
            .then(|| {
                self.project_sessions
                    .projects
                    .iter()
                    .find(|slot| {
                        slot.task_space.repository_id == task_space_preview.repository_id
                            && slot.task_space.is_integration()
                    })
                    .map(|slot| slot.color)
            })
            .flatten();
        // 優先順: 親の色（Task worktree）> `.necoder` > DB に焼いた色 > 未使用パレット色。
        let color = inherited.unwrap_or(match identity.color {
            Some(color) if !self.color_in_use(color) => color,
            _ => self
                .stored_project_color(&worktree)
                .unwrap_or_else(|| self.next_free_color()),
        });
        let remote_host = worktree
            .host()
            .is_remote()
            .then(|| SharedString::from(worktree.host().display_name().to_string()));
        let mut slot = ProjectSlot {
            task_space: task_space_preview,
            name: worktree.name().into(),
            branch: None,
            remote_host,
            color,
            identity_color: identity.color,
            worktree: Rc::new(worktree),
            explorer: ExplorerProject::default(),
            open_files: Vec::new(),
            active_file: 0,
            pinned_files: Vec::new(),
            icon: identity.icon,
            icon_image: identity.icon_image,
            worktree_branch: branch,
        };
        // remote のツリーは slot をレールに載せてから背景で読む（下の `refresh_explorer_for`）。
        let is_remote = slot.worktree.is_remote();
        if !is_remote {
            slot.refresh();
        }
        let session = Self::create_project_session(
            Some(&slot),
            self.theme.clone(),
            self.explorer_mode(cx),
            self.persistence.storage.clone(),
            cx,
        );
        let index = self.project_sessions.projects.len();
        self.project_sessions.projects.push(slot);
        if index == 0 {
            self.project_sessions.sessions[0] = session;
        } else {
            self.project_sessions.sessions.push(session);
        }
        // 決めた色を DB へ焼く（次に開くときも同じ色・並び順に依存しない）。
        self.persist_project_color(index);
        if adopted.is_some() {
            // 台帳に Task として残す（再起動してもブランチ名の判定で統合先へ戻らない）。
            self.make_task_space(index, cx);
        }
        // 統合先が増えたら Captain の席を予約する（再起動後の席の付け直しと同じ・captain.rs）。
        self.sync_captain_seat_claims(cx);
        // レールの worktree が増えた = Fleet の worktree 一覧を読み直す（O21・作った直後の worktree を
        // 「消えています」と見間違えない）。
        self.forget_fleet_worktrees();
        self.update_agent_destination_for(index, cx);
        self.sync_agent_on_screen(cx);
        if is_remote {
            self.refresh_explorer_for(index, cx);
            self.ensure_connection_pumps(cx);
        }
        // switch_project は window が要る（subscribe 経由に無い）ため、次の render で消化する。
        self.overlays.pending_project_switch = Some(index);
        cx.notify();
    }

    /// この色が既にレールのどれかのスロットで使われているか（色衝突の判定・小さな誤差を許容）。
    pub(crate) fn color_in_use(&self, color: Hsla) -> bool {
        self.project_sessions
            .projects
            .iter()
            .any(|slot| colors_close(slot.color, color))
    }

    /// レールで未使用のパレット色（無ければスロット数で回す）。同色 2 枚を避けて方向感覚を保つ。
    pub(crate) fn next_free_color(&self) -> Hsla {
        (0..theme_core::IDENTITY_PALETTE_HEXES.len())
            .map(project_color)
            .find(|color| !self.color_in_use(*color))
            .unwrap_or_else(|| project_color(self.project_sessions.projects.len()))
    }

    // ── レール項目の右クリックメニュー（M10-2） ──

    /// レール項目の右クリックメニューを開く（色スウォッチ + 新規窓 / 外す / worktree・ブランチ削除）。
    pub(crate) fn open_rail_menu(
        &mut self,
        index: usize,
        position: Point<gpui::Pixels>,
        cx: &mut Context<Self>,
    ) {
        self.overlays.color_picker = None;
        self.overlays.rail_menu = Some(RailMenuState {
            project_index: index,
            position,
        });
        cx.notify();
    }

    pub(crate) fn close_rail_menu(&mut self, cx: &mut Context<Self>) {
        if self.overlays.rail_menu.take().is_some() {
            cx.notify();
        }
    }

    /// スロットを**レールから外す**（表示のみ。ディスク・ブランチ・worktree は無傷＝安全側）。
    /// アクティブを外したら隣のスロットへビューを張り替える。最後の1枚は残す。
    pub(crate) fn remove_project_slot(
        &mut self,
        index: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.overlays.rail_menu = None;
        // レールの worktree が減った = Fleet の worktree 一覧を読み直す（O21）。
        self.forget_fleet_worktrees();
        if self.project_sessions.projects.len() <= 1 {
            self.push_toast(
                SharedString::from(i18n::t!("rail.cannot_remove_last")),
                self.accent(),
                cx,
            );
            cx.notify();
            return;
        }
        if index >= self.project_sessions.projects.len() {
            return;
        }
        let was_active = index == self.project_sessions.active;
        self.project_sessions.projects.remove(index);
        self.project_sessions.sessions.remove(index);
        // active index を詰める（後ろの要素が 1 つ前へずれる。ロジックは純関数でテスト済み）。
        self.project_sessions.active = active_index_after_removal(
            self.project_sessions.active,
            index,
            self.project_sessions.projects.len(),
        );
        if was_active {
            // アクティブを外した → 新しいアクティブスロットのビュー（タブ/LSP/端末/git/監視）へ張り替える。
            self.load_active_slot(window, cx);
        }
        self.sync_captain_seat_claims(cx);
        self.save_state(cx);
        cx.notify();
    }

    /// worktree（+任意でブランチ）を消してレールから外す共通経路。背景で git を叩き完了後にスロットを外す。
    /// `git worktree remove` は対象ツリーの中からは実行できないため、メイン作業ツリーの dir で叩く。
    pub(crate) fn delete_slot_worktree_impl(
        &mut self,
        index: usize,
        also_branch: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.overlays.rail_menu = None;
        self.chrome.fleet_cell_menu = None;
        // 消す前にそこで走っているエージェントを止める（削除中に worktree へ書かれるのを防ぐ）。
        if let Some(session) = self.project_sessions.sessions.get(index) {
            for panel in &session.fleet_agents {
                panel.update(cx, |panel, cx| panel.cancel_all_turns(cx));
            }
        }
        // レール最後の1枚の worktree を消すと空レール＋ディスク破壊になる → 事前に断る（安全側）。
        if self.project_sessions.projects.len() <= 1 {
            self.push_toast(
                SharedString::from(i18n::t!("rail.cannot_remove_last")),
                self.accent(),
                cx,
            );
            cx.notify();
            return;
        }
        let Some(slot) = self.project_sessions.projects.get(index) else {
            return;
        };
        let Some(handle) = window.window_handle().downcast::<Workspace>() else {
            return;
        };
        let host = slot.worktree.host().clone();
        let target = slot.worktree.root().to_path_buf();
        let branch = slot.worktree_branch.clone();
        let Some(git_panel) = self
            .project_sessions
            .sessions
            .get(index)
            .map(|session| session.git_panel.clone())
        else {
            return;
        };
        git_panel.update(cx, |panel, cx| panel.set_busy(true, cx));
        let target_for_id = target.clone();
        cx.spawn(async move |_workspace, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    // メイン作業ツリー（一覧の先頭 = 対象以外）の dir から、その root の host で remove を叩く
                    // （SSH の Task worktree の host は root = 対象なので、本体の dir は root の外で断られる）。
                    let main =
                        project::main_worktree_of_on(host.as_ref(), &target).ok_or_else(|| {
                            anyhow::anyhow!(i18n::t!("explorer.main_worktree_undeletable"))
                        })?;
                    let doomed_branch = branch.as_deref().filter(|_| also_branch);
                    project::remove_worktree_from_main_on(
                        host.as_ref(),
                        &main,
                        &target,
                        doomed_branch,
                    )?;
                    Ok::<(Option<String>, bool), anyhow::Error>((branch, also_branch))
                })
                .await;
            let _ = handle.update(cx, |workspace, window, cx| {
                git_panel.update(cx, |panel, cx| panel.set_busy(false, cx));
                match result {
                    Ok((branch, also_branch)) => {
                        let message = if also_branch {
                            i18n::t!("git.branch_deleted", "branch" => branch.unwrap_or_default())
                        } else {
                            i18n::t!("git.worktree_removed")
                        };
                        workspace.push_toast(SharedString::from(message), workspace.accent(), cx);
                        if let Some(index) = workspace
                            .project_sessions
                            .projects
                            .iter()
                            .position(|slot| slot.worktree.root() == target_for_id.as_path())
                        {
                            // 消えた TaskSpace のセルは編隊グリッドからも外す（幽霊セルを残さない）。
                            let space = workspace.project_sessions.projects[index]
                                .task_space
                                .id
                                .clone();
                            workspace.remove_fleet_cells_for(&space);
                            // その Task の Captain の分解案の行も閉じる（「やり直す」で消した Task を作り直さない・R09）。
                            workspace.close_proposal_rows_for_task(&space, &target_for_id, cx);
                            workspace.remove_project_slot(index, window, cx);
                        }
                    }
                    Err(error) => workspace.push_toast(
                        SharedString::from(format!("{error:#}")),
                        workspace.accent(),
                        cx,
                    ),
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(crate) fn open_folder_as_window(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        self.hide_context_menu(cx);
        cx.notify();
        let Some(host) = self
            .active_worktree()
            .map(|worktree| worktree.host().clone())
        else {
            self.open_source_as_window(ProjectSource::local(path), cx);
            return;
        };
        if !host.is_remote() {
            match host.host_for_project(&path) {
                Ok(host) => self.open_source_as_window(ProjectSource::new(host, path), cx),
                Err(error) => eprintln!("別 project を開けない: {error:#}"),
            }
            return;
        }
        // remote の `host_for_project` は OpenProject の往復。背景で開いてから新窓を出す。
        // 新窓は「復元」と同じ遅延経路（`ProjectSource::restored` → `hydrate_restored_projects`）
        // で組み立て、窓を出すのに接続を待たない。root はここで正規化しておく（復元の契約）。
        cx.spawn(async move |workspace, cx| {
            let source = cx
                .background_executor()
                .spawn(async move {
                    let host = host.host_for_project(&path)?;
                    let root = host.canonicalize(&path)?;
                    Ok::<_, anyhow::Error>(ProjectSource::restored(host, root))
                })
                .await;
            let _ = workspace.update(cx, |workspace, cx| match source {
                Ok(source) => workspace.open_source_as_window(source, cx),
                Err(error) => workspace.push_toast(
                    SharedString::from(format!("{error:#}")),
                    workspace.accent(),
                    cx,
                ),
            });
        })
        .detach();
    }

    /// ディレクトリを**現在のウィンドウのレール**にプロジェクトとして開く（browse 中の「ここを開く」）。
    /// remote の worktree から呼べば同じ SSH 接続を再利用（`host_for_project`・再接続なし）＝
    /// home に繋いで → ツリーを辿って → このフォルダを開く、の最後の一歩。新窓は作らない
    /// （新窓が要るなら「新しいウィンドウで開く」・open_folder_as_window との対）。「最近」にも記録。
    pub(crate) fn open_dir_in_rail(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        self.hide_context_menu(cx);
        cx.notify();
        let current = self
            .active_worktree()
            .map(|worktree| worktree.host().clone())
            .unwrap_or_else(host::LocalHost::shared);
        if !current.is_remote() {
            match current.host_for_project(&path) {
                Ok(host) => {
                    self.record_recent_project(host.as_ref(), &path, cx);
                    self.open_folder_in_rail(host, path, None, cx);
                }
                Err(error) => {
                    self.push_toast(SharedString::from(format!("{error:#}")), self.accent(), cx)
                }
            }
            return;
        }
        // remote の `host_for_project` は OpenProject の往復。背景で開いてからレールへ。
        cx.spawn(async move |workspace, cx| {
            let opened = cx
                .background_executor()
                .spawn(async move { current.host_for_project(&path).map(|host| (host, path)) })
                .await;
            let _ = workspace.update(cx, |workspace, cx| match opened {
                Ok((host, path)) => {
                    workspace.record_recent_project(host.as_ref(), &path, cx);
                    workspace.open_folder_in_rail(host, path, None, cx);
                }
                Err(error) => workspace.push_toast(
                    SharedString::from(format!("{error:#}")),
                    workspace.accent(),
                    cx,
                ),
            });
        })
        .detach();
    }

    /// ProjectSource を新しいウィンドウで開く（ローカル folder / SSH の共通経路）。
    pub(crate) fn open_source_as_window(&mut self, source: ProjectSource, cx: &mut Context<Self>) {
        self.open_source_as_window_at(source, None, cx);
    }

    /// `origin` = 新窓のスクリーン座標（擬似 tear-off のドロップ位置・M13）。None は中央。
    pub(crate) fn open_source_as_window_at(
        &mut self,
        source: ProjectSource,
        origin: Option<gpui::Point<gpui::Pixels>>,
        cx: &mut Context<Self>,
    ) {
        // 新しい窓は上書き前のテーマを受け取り、自分で上書きを当てる。
        let theme = self.theme_base.clone();
        let storage = self.persistence.storage.clone();
        let bounds = match origin {
            Some(origin) => Bounds::new(origin, size(px(1280.0), px(800.0))),
            None => Bounds::centered(None, size(px(1280.0), px(800.0)), cx),
        };
        let opened = cx.open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                titlebar: Some(TitlebarOptions {
                    title: Some("necoder".into()),
                    appears_transparent: true,
                    traffic_light_position: Some(point(px(13.0), px(13.0))),
                }),
                is_movable: crate::WINDOW_IS_MOVABLE,
                // Linux は OS の titlebar を外して自前で描く（client_decorations.rs）。
                window_decorations: crate::WINDOW_DECORATIONS,
                window_background: crate::WINDOW_BACKGROUND,
                // Linux のドックの名前とアイコン（necoder crate の desktop_entry.rs と突き合わせる）。
                app_id: crate::window_app_id(),
                ..Default::default()
            },
            move |window, cx| {
                crate::identify_window(window);
                // 新窓は DB を共有し、自分の行（新しい窓 ID）だけを書く。閉じたら閉じ印。
                let persistence = Some(WindowPersistence {
                    window_id: storage
                        .as_ref()
                        .map(|_| crate::persistence::new_window_session_id()),
                    storage,
                });
                if let Some(persistence) = &persistence {
                    crate::persistence::install_window_close_hook(window, cx, persistence);
                }
                cx.new(|cx| {
                    Workspace::new_sources(vec![source.clone()], theme.clone(), persistence, cx)
                })
            },
        );
        if let Err(error) = opened {
            eprintln!("新規ウィンドウを開けない: {error}");
        }
    }

    /// 複数のパスを 1 行ずつクリップボードへコピーする（⌥⌘C で 2 件以上を選んでいる時）。
    pub(crate) fn copy_paths(&mut self, paths: &[PathBuf], cx: &mut Context<Self>) {
        let text = paths
            .iter()
            .map(|path| path.display().to_string())
            .collect::<Vec<_>>()
            .join("\n");
        cx.write_to_clipboard(ClipboardItem::new_string(text));
        self.hide_context_menu(cx);
        let color = self.accent();
        self.push_toast(
            i18n::t!("explorer.copied_paths", "n" => paths.len()).into(),
            color,
            cx,
        );
    }

    /// パスをクリップボードへコピー。何も起きないように見えるので、コピーした物をトーストで返す。
    pub(crate) fn copy_path(&mut self, path: &Path, cx: &mut Context<Self>) {
        let text = path.display().to_string();
        cx.write_to_clipboard(ClipboardItem::new_string(text.clone()));
        self.hide_context_menu(cx);
        let color = self.accent();
        self.push_toast(
            i18n::t!("explorer.copied_path", "path" => text).into(),
            color,
            cx,
        );
    }

    /// アクティブ project のエクスプローラの選択を解除する（右クリックの新規作成の前など）。
    pub(crate) fn clear_explorer_selection(&mut self) {
        let active = self.project_sessions.active;
        if let Some(slot) = self.project_sessions.slot_mut(active) {
            slot.explorer.selection.clear();
        }
    }

    /// アクティブ project のエクスプローラで `path` を選択にする（ツリーのフォルダを押した時）。
    pub(crate) fn select_explorer_entry(&mut self, path: PathBuf) {
        let active = self.project_sessions.active;
        if let Some(slot) = self.project_sessions.slot_mut(active) {
            slot.explorer.selection.select_only(path);
        }
    }

    /// ツリーの行を ⌘（Windows は Ctrl）/ Shift 付きで押した: 選択だけを変える（開かない・フォルダも
    /// 開閉しない）。⌘ = 足す / 外す（起点をここへ）・Shift = 起点からここまで（見えている行の並び・
    /// 起点は動かさない）。修飾キーが無ければ何もせず false（普通のクリックとして扱う）。
    pub(crate) fn modified_click_explorer_entry(
        &mut self,
        path: PathBuf,
        modifiers: gpui::Modifiers,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let toggle = modifiers.secondary(cx);
        if !toggle && !modifiers.shift {
            return false;
        }
        let active = self.project_sessions.active;
        if let Some(slot) = self.project_sessions.slot_mut(active) {
            let explorer = &mut slot.explorer;
            if modifiers.shift {
                explorer.selection.select_range(path, &explorer.rows);
            } else {
                explorer.selection.toggle(path);
            }
        }
        // 開かないので、キー（⌘⌫ / ⌥⌘C / Esc）の宛先はエクスプローラのまま。
        self.focus_explorer(window, cx);
        cx.notify();
        true
    }

    /// ⌘⌫ / Delete（エクスプローラにフォーカスがある時）: 選んでいる全部を、手元ならゴミ箱へ・
    /// 接続先なら確かめてから完全に削除。名前の入力中は入力欄の文字の削除のまま（入力欄の
    /// 割り当てが先に効くのでここへは来ないが、来ても下へ渡す）。
    pub(crate) fn delete_explorer_selection(
        &mut self,
        _: &DeleteExplorerSelection,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.explorer_naming(cx).is_some() {
            cx.propagate();
            return;
        }
        let Some(slot) = self.active_slot() else {
            return;
        };
        let root = slot.worktree.root().to_path_buf();
        // project の根そのもの（カラム表示で根に入った時の選択）・根の外は消さない。
        let paths: Vec<PathBuf> = slot
            .explorer
            .selection
            .in_row_order(&slot.explorer.rows)
            .into_iter()
            .filter(|path| path.starts_with(&root) && *path != root)
            .collect();
        if paths.is_empty() {
            return;
        }
        self.trash_entries(paths, window, cx);
    }

    /// エクスプローラでファイルを押した（ツリー / カラム / アイコン共通）。1 回目はプレビュータブ、
    /// ダブルクリックは OS の既定のアプリ（Finder と同じ手癖・2026-09-30 本人要望。1 回目で necoder
    /// にも開いている）。既定のアプリはこの Mac の上にしか無いので、SSH 先のファイルのダブルクリックは
    /// 従来どおり普通のタブにする。
    pub(crate) fn click_explorer_file(
        &mut self,
        path: PathBuf,
        click_count: usize,
        is_local: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match explorer_file_click(click_count, is_local) {
            ExplorerFileClick::Preview => {
                self.chrome.explorer_clicked_file = Some(path.clone());
                self.open_file_preview(path, window, cx);
            }
            ExplorerFileClick::DefaultApp => self.open_with_default_app(&path, cx),
            ExplorerFileClick::Keep => self.open_file(path, window, cx),
        }
    }

    /// Finder で表示（親フォルダを開いて選択・ローカルのみ）。Linux は「フォルダーを開く」。
    /// 失敗は画面で知らせる（以前はコンソールだけで、Windows では押しても何も起きなかった）。
    pub(crate) fn reveal_in_finder(&mut self, path: &Path, cx: &mut Context<Self>) {
        match project::reveal_in_finder_local(path) {
            Ok(Some(opening)) => self.run_folder_opening(opening, cx),
            Ok(None) => {}
            Err(error) => self.push_reveal_failure(&error, cx),
        }
        self.hide_context_menu(cx);
    }

    /// 「フォルダーを開く」（Linux）を画面を止めずに行い、開けなければ理由を知らせる。
    pub(crate) fn run_folder_opening(
        &mut self,
        opening: project::FolderOpening,
        cx: &mut Context<Self>,
    ) {
        let (sender, receiver) = futures::channel::oneshot::channel();
        let started = opening.run_in_background(move |result| {
            if sender.send(result).is_err() {
                eprintln!("フォルダーを開いた結果を受け取る窓がもう無い");
            }
        });
        if let Err(error) = started {
            self.push_reveal_failure(&error, cx);
            return;
        }
        cx.spawn(async move |workspace, cx| {
            let Ok(Err(error)) = receiver.await else {
                return;
            };
            let reported =
                workspace.update(cx, |workspace, cx| workspace.push_reveal_failure(&error, cx));
            if let Err(error) = reported {
                eprintln!("フォルダーを開けなかったことを知らせられない: {error:#}");
            }
        })
        .detach();
    }

    pub(crate) fn push_reveal_failure(&mut self, error: &anyhow::Error, cx: &mut Context<Self>) {
        self.push_failure_toast(
            SharedString::from(i18n::t!("explorer.reveal_failed", "error" => format!("{error:#}"))),
            None,
            cx,
        );
    }

    /// OS の既定アプリで開く（ファイル=関連付けアプリ / フォルダ=Finder・エクスプローラー・ローカルのみ）。
    pub(crate) fn open_with_default_app(&mut self, path: &Path, cx: &mut Context<Self>) {
        if let Err(error) = project::open_with_default_app_local(path) {
            self.push_failure_toast(
                SharedString::from(
                    i18n::t!("explorer.open_default_failed", "error" => format!("{error:#}")),
                ),
                None,
                cx,
            );
        }
        self.hide_context_menu(cx);
    }

    /// 対話でファイルを開いた・選んだことを、アクティブ project の「最近開いた」の先頭へ（⌘P・D19）。
    pub(crate) fn note_recent_file(&mut self, path: &Path) {
        let active = self.project_sessions.active;
        if let Some(slot) = self.project_sessions.slot_mut(active) {
            slot.explorer.note_opened(path);
        }
    }

    /// ファイルを開く（⌘P・SSH 先のファイルのダブルクリック・検索ジャンプ・F12 等の対話経路）。
    /// **読み込みは背景スレッド**（remote は 30s ブロックしうる — ARCHITECTURE §9）。
    /// プレビュータブで開いていたら普通のタブにする（開き直した＝そのファイルを使う意思）。
    pub(crate) fn open_file(&mut self, path: PathBuf, window: &mut Window, cx: &mut Context<Self>) {
        self.open_file_as(path, false, window, cx);
    }

    /// [`Self::open_file`] の本体。`preview` = プレビュータブで開く（エクスプローラの 1 回クリック・
    /// `open_file_preview`）。
    pub(crate) fn open_file_as(
        &mut self,
        path: PathBuf,
        preview: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // 対話でファイルを開いたら設定ホームは退き、AI 全画面も畳む（起動復元の open_file_sync には
        // 入れない＝未オンボーディング時に settings を出しっぱなしにするゲートを壊さないため）。
        // 全画面のままだと中央が Agent なので、開いたタブが画面に出ない。
        self.chrome.show_settings = false;
        self.exit_agent_full_screen(cx);
        // Web タブの鍵（URL）は Web タブとして開く（⌘⇧T の復元もファイルと同じこの道を通る）。
        if let Some(url) = web_tab_url(&path) {
            self.open_web_tab(url, window, cx);
            return;
        }
        // 内蔵の配信で開いていた HTML（鍵は `file://`）も Web タブに戻す。
        if let Some(file) = static_tab_file(&path) {
            self.open_static_web_tab(file, window, cx);
            return;
        }
        self.note_recent_file(&path);
        // 既に開いていれば重複タブを作らず、そのタブへ切り替える。
        if let Some(index) = self.tabs.iter().position(|tab| tab.path == path) {
            if !preview {
                self.keep_preview_tab(index, cx);
            }
            self.select_tab(index, window, cx);
            return;
        }
        if preview {
            self.pending_preview_tab = Some(path.clone());
        } else if self.pending_preview_tab.as_ref() == Some(&path) {
            // プレビューで読み込み中に普通に開き直された（⌘P・SSH 先のダブルクリック）＝普通のタブで開く。
            self.pending_preview_tab = None;
        }
        let Some(host) = self.active_host() else {
            return;
        };
        let Some(handle) = window.window_handle().downcast::<Workspace>() else {
            return;
        };
        let read_path = path.clone();
        cx.spawn(async move |_workspace, cx| {
            let content = cx
                .background_executor()
                .spawn(async move { host.read_file(&read_path) })
                .await;
            let _ = handle.update(cx, |workspace, window, cx| match content {
                Ok(content) => workspace.open_loaded_file(path, content, window, cx),
                Err(error) => eprintln!("ファイルを開けない: {error:#}"),
            });
        })
        .detach();
    }

    /// ファイルを**同期で**開く（起動復元・レール/ブランチ切替の `open_slot_files` 専用）。
    /// 対話経路は [`Self::open_file`]（背景読み込み）。同期版はタブの並び順を保つために残す。
    pub(crate) fn open_file_sync(
        &mut self,
        path: PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(index) = self.tabs.iter().position(|tab| tab.path == path) {
            self.select_tab(index, window, cx);
            return;
        }
        // 復元するタブ列の中の Web タブ（鍵が URL）。モードは触らずにタブだけ戻す。
        if let Some(url) = web_tab_url(&path) {
            self.show_web_tab(url, window, cx);
            return;
        }
        if let Some(file) = static_tab_file(&path) {
            self.show_static_web_tab(file, window, cx);
            return;
        }
        let Some(host) = self.active_host() else {
            return;
        };
        let content = match host.read_file(&path) {
            Ok(content) => content,
            Err(error) => {
                eprintln!("ファイルを開けない: {error:#}");
                return;
            }
        };
        self.open_loaded_file(path, content, window, cx);
    }

    /// ファイルを開いて（既に開いていれば切替えて）、**開き終わったエディタ**へ `apply` を実行する。
    /// open_file は背景読みなので「開いてからジャンプ」はこの合流点を使う（旧バッファへの誤 reveal 防止）。
    pub(crate) fn open_file_then(
        &mut self,
        path: PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
        apply: impl FnOnce(&mut EditorView, &mut Context<EditorView>) + 'static,
    ) {
        self.note_recent_file(&path);
        if let Some(index) = self.tabs.iter().position(|tab| tab.path == path) {
            self.select_tab(index, window, cx);
            if let Some(editor) = self.active_editor() {
                editor.update(cx, |view, cx| apply(view, cx));
            }
            return;
        }
        let Some(host) = self.active_host() else {
            return;
        };
        let Some(handle) = window.window_handle().downcast::<Workspace>() else {
            return;
        };
        let read_path = path.clone();
        cx.spawn(async move |_workspace, cx| {
            let content = cx
                .background_executor()
                .spawn(async move { host.read_file(&read_path) })
                .await;
            let _ = handle.update(cx, |workspace, window, cx| match content {
                Ok(content) => {
                    workspace.open_loaded_file(path, content, window, cx);
                    if let Some(editor) = workspace.active_editor() {
                        editor.update(cx, |view, cx| apply(view, cx));
                    }
                }
                Err(error) => eprintln!("ファイルを開けない: {error:#}"),
            });
        })
        .detach();
    }

    /// 表示専用タブ（画像 / PDF）を追加してアクティブにする。バッファも LSP も持たないので
    /// エディタタブの購読群は要らず、選択状態・git・永続化の更新だけを共通で済ませる。
    fn push_display_only_tab(
        &mut self,
        path: PathBuf,
        content: TabContent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let tab = EditorTab {
            path: path.clone(),
            content,
            transient: false,
            pinned: false,
            preview: false,
        };
        let handle = tab.focus_handle(cx);
        window.focus(&handle, cx);
        self.tabs.push(tab);
        self.active_tab = self.tabs.len() - 1;
        let active = self.project_sessions.active;
        if let Some(slot) = self.project_sessions.slot_mut(active) {
            slot.explorer.selection.select_only(path);
        }
        self.sync_active_slot();
        self.refresh_git_status(cx);
        self.save_state(cx);
        cx.notify();
    }

    /// 読み込み済み内容からタブを開く（open_file / open_file_sync の合流点）。プレビューで開こうと
    /// していたファイルなら、新しいタブをプレビューにして前のプレビューを置き換える（O26）。
    pub(crate) fn open_loaded_file(
        &mut self,
        path: PathBuf,
        content: host::FileContent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let as_preview = self.pending_preview_tab.as_ref() == Some(&path);
        if as_preview {
            self.pending_preview_tab = None;
        }
        let tab_count = self.tabs.len();
        self.open_loaded_tab(path.clone(), content, window, cx);
        if as_preview && self.tabs.len() == tab_count + 1 {
            self.settle_preview_tab(&path, window, cx);
        }
    }

    /// [`Self::open_loaded_file`] の本体（タブを 1 枚足してアクティブにする）。
    fn open_loaded_tab(
        &mut self,
        path: PathBuf,
        content: host::FileContent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // ⌘P の「最近開いた」（D19）。対話で開いた分は `open_file` が先頭へ寄せ済みなので、
        // ここは起動時の復元・プロジェクト切替で開き直した分を古い側へ足すだけ。
        let active = self.project_sessions.active;
        if let Some(slot) = self.project_sessions.slot_mut(active) {
            slot.explorer.note_reopened(&path);
        }
        // 読み込み中に同じファイルが開かれていたら切り替えるだけ。
        if let Some(index) = self.tabs.iter().position(|tab| tab.path == path) {
            self.select_tab(index, window, cx);
            return;
        }
        // 新しいタブがアクティブになる ＝ ⌘F バー・hover は畳む。
        self.dismiss_buffer_search(cx);
        self.close_hover(cx);
        let Some(host) = self.active_host() else {
            return;
        };
        // 画像はテキストバッファを作らず画像タブとして開く（編集・保存・LSP は関与しない）。
        if image_view::is_image_path(&path) {
            let theme = self.theme.clone();
            let view = cx.new(|cx| ImageView::new(&path, content.bytes, theme, cx));
            self.push_display_only_tab(path, TabContent::Image(view), window, cx);
            return;
        }
        // PDF も同じ扱い。自前でデコードせず OS のビューア（macOS = WKWebView の PDFKit /
        // Windows = WebView2）に file:// を渡す。local は元のファイルを直接読ませるのでバイト列は
        // 捨てられ、remote だけがローカル複製の材料に使う（PdfView::new）。
        if pdf_view::is_pdf_path(&path) {
            let theme = self.theme.clone();
            let remote = host.is_remote();
            let view = cx.new(|cx| PdfView::new(&path, remote, content.bytes, theme, cx));
            let evict_minutes = settings::get(cx).html_preview_evict_minutes;
            view.update(cx, |view, cx| view.set_evict_minutes(evict_minutes, cx));
            self.push_display_only_tab(path, TabContent::Pdf(view), window, cx);
            return;
        }
        let buffer = match Buffer::from_content(host.clone(), &path, content) {
            Ok(buffer) => buffer,
            Err(error) => {
                eprintln!("ファイルを開けない: {error:#}");
                return;
            }
        };
        let theme = self.theme.clone();
        // プロジェクトではその色、Chat ではいま見ているチャットのスレッド色（`accent()`）。
        let accent = self.accent();
        let editor = cx.new(|cx| EditorView::new(buffer, theme, accent, cx));
        // チャットの `artifacts/` の中の HTML は**エージェントが書いた JavaScript**なので、どの経路で
        // 開いても閉じ込めて見せる（`file://` だとページから手元のファイルを読める）。タブ生成の
        // この一点で決めるので、`▣ プレビュー`・パスのリンク・⌘⇧V のどれから出しても同じ扱いになる。
        if let Some(root) = chat_core::folder::chats_root(Some(&settings::get(cx).chat.directory))
            .and_then(|chats| chat_core::folder::artifacts_root_of(&chats, &path))
        {
            editor.update(cx, |view, cx| view.sandbox_html_preview(root, cx));
        }
        // settings の実効化（M10-13）: font_size/tab_size/soft_wrap を適用（live 変更は observe_global）。
        {
            let current = settings::get(cx);
            let soft_wrap = current.soft_wrap || std::env::var_os("NECODER_SOFT_WRAP").is_some();
            let (font_size, tab_size) = (current.font_size, current.tab_size);
            editor.update(cx, |view, cx| {
                view.set_typography(font_size, tab_size, cx);
                view.set_soft_wrap(soft_wrap, cx);
                view.set_html_preview_evict_minutes(current.html_preview_evict_minutes, cx);
            });
        }

        let handle = editor.read(cx).focus_handle(cx);
        window.focus(&handle, cx);
        // 変更を監視（再描画 + LSP didChange）+ 確定入力（補完の自動トリガ）+ hover dwell を購読。タブごとに持つ。
        let observation = cx.observe(&editor, Self::on_editor_changed);
        let input_subscription = cx.subscribe_in(&editor, window, Self::on_editor_typed);
        let hover_subscription = cx.subscribe_in(&editor, window, Self::on_editor_hover);
        let link_subscription = cx.subscribe_in(&editor, window, Self::on_preview_link);
        let blur_subscription = self.auto_save_on_blur(&editor, window, cx);
        self.tabs.push(EditorTab {
            path: path.clone(),
            content: TabContent::Editor {
                editor,
                _observation: observation,
                _input_subscription: input_subscription,
                _hover_subscription: hover_subscription,
                _link_subscription: link_subscription,
                _blur_subscription: blur_subscription,
            },
            transient: false,
            pinned: false,
            preview: false,
        });
        self.active_tab = self.tabs.len() - 1;

        let active = self.project_sessions.active;
        if let Some(slot) = self.project_sessions.slot_mut(active) {
            slot.explorer.selection.select_only(path.clone());
        }
        self.sync_active_slot();
        self.refresh_git_status(cx);
        // LSP: この拡張子にサーバがあれば起動 + didOpen（初期化済みなら即 didOpen）。
        let has_language_server = self
            .active_editor()
            .and_then(|editor| {
                let view = editor.read(cx);
                view.buffer().path().map(|path| {
                    language_server_for(path, view.buffer().host().is_remote()).is_some()
                })
            })
            .unwrap_or(false);
        if has_language_server {
            self.ensure_lsp(cx);
            if self.lsp_initialized {
                self.lsp_did_open_active(cx);
            }
            // 既知の診断があれば即反映。
            self.push_active_diagnostics(cx);
        }
        // 開発用: NECODER_SPLIT=1 で右分割ペインを開いた状態で撮る。
        if self.split_editor.is_none() && std::env::var_os("NECODER_SPLIT").is_some() {
            self.toggle_split(&SplitRight, window, cx);
        }
        self.save_state(cx);
        cx.notify();
    }

    /// エクスプローラの手動更新（ヘッダ右端の ↻）。監視（`handle_watch_events`）と同じ反映を
    /// アクティブプロジェクト全体に行う: ツリー再構築 + git 色 + アクティブエディタの gutter diff。
    pub(crate) fn refresh_explorer(&mut self, cx: &mut Context<Self>) {
        let active = self.project_sessions.active;
        // remote は読み取りを背景へ（同期で読むと接続が不調なとき ↻ を押すたびに固まる）。
        self.refresh_explorer_for(active, cx);
        self.refresh_git_status_for(active, cx);
        if let Some(editor) = self.active_editor() {
            editor.update(cx, |view, cx| view.refresh_diff(cx));
        }
        cx.notify();
    }

    /// この窓の DB 上の行 ID（永続化しない窓は None）。⌘Q 時の「開いていた窓の集合」に使う。
    pub fn window_session_id(&self) -> Option<String> {
        self.persistence
            .session_writer
            .as_ref()
            .map(|writer| writer.window_id().to_string())
    }

    /// ユーザーがこの窓を閉じた印を DB の自分の行へ付ける（次回起動で復元しない）。
    /// OS 経由の閉じは `install_window_close_hook` が呼ぶ。自前 titlebar の × はこれを直接呼ぶ。
    ///
    /// 閉じ印を付けると以後この窓は書けなくなるので、**今のタブ列を書き切ってから**印を付ける
    /// （郵便受けに残っていた分を捨てると、直前に閉じたタブが次回起動で復活する）。
    pub(crate) fn mark_window_closed(&mut self) {
        self.sync_active_slot();
        let payload = encode_window_session(&self.persisted_state());
        if let Some(writer) = self.persistence.session_writer.as_ref() {
            writer.close(payload);
        }
    }

    /// この窓のセッション（プロジェクト列・各プロジェクトのタブ列）を DB の自分の行へ書く。
    /// 書き込みは `WindowSessionWriter` が background で合流する（UI スレッドで DB を待たない・順序保証）。
    pub(crate) fn save_state(&self, cx: &App) {
        let Some(writer) = self.persistence.session_writer.as_ref() else {
            return;
        };
        let Some(payload) = encode_window_session(&self.persisted_state()) else {
            return;
        };
        writer.save(payload, cx.background_executor());
    }

    pub(crate) fn persisted_state(&self) -> PersistedState {
        PersistedState {
            projects: self
                .project_sessions
                .projects
                .iter()
                .map(|slot| PersistedProject {
                    root: slot.worktree.root().to_path_buf(),
                    open_files: slot.open_files.clone(),
                    active_file: slot.active_file,
                    remote_uri: slot.worktree.host().project_uri(slot.worktree.root()),
                    pinned_files: slot.pinned_files.clone(),
                })
                .collect(),
            active: self.project_sessions.active,
            fleet_mode: self.chrome.fleet_mode,
            chat_mode: self.chat_mode(),
            chat_active: self.chrome.chat_shown.clone(),
            left_dock_width: self.chrome.explorer_width,
            stage_pinned: self
                .chrome
                .stage_pinned
                .iter()
                .map(|space| space.as_str().to_string())
                .collect(),
            stage_columns: self.chrome.stage_columns,
        }
    }

    /// 窓セッションの payload から「面」の状態（Fleet / Chat・左ドック幅）を戻す。プロジェクト列とタブ列は
    /// 起動時に別経路（`SavedProject`）で戻すので、ここは [`Self::persisted_state`] の残りの対。
    pub fn restore_window_state(&mut self, payload: &str, cx: &mut Context<Self>) {
        let Ok(saved) = serde_json::from_str::<PersistedState>(payload) else {
            return;
        };
        self.chrome.fleet_mode = saved.fleet_mode && !saved.chat_mode;
        // Chat へ入るには window が要る（フォーカスの付け直し）ので、次の描画で消化する。
        self.chrome.pending_chat_mode = saved.chat_mode;
        self.chrome.chat_restore = saved.chat_active;
        if saved.left_dock_width >= 160.0 {
            self.chrome.explorer_width = saved.left_dock_width.min(720.0);
        }
        self.chrome.show_herd |= saved.fleet_mode;
        // 舞台のピンと列数（O21）。消えた Task のピンは舞台に出る時に読み飛ばされる。
        self.chrome.stage_pinned = saved
            .stage_pinned
            .into_iter()
            .take(3)
            .map(SpaceId)
            .collect();
        if (1..=3).contains(&saved.stage_columns) {
            self.chrome.stage_columns = saved.stage_columns;
        }
        cx.notify();
    }

    /// 終了直前は background task に任せず、現時点の Workspace 列とタブ列を DB へ同期保存する。
    pub(crate) fn flush_window_session_for_quit(&mut self) {
        self.sync_active_slot();
        let Some(payload) = encode_window_session(&self.persisted_state()) else {
            return;
        };
        if let Some(writer) = self.persistence.session_writer.as_ref() {
            writer.flush_for_quit(payload);
        }
    }

    // ── オーバーレイ（Picker） ──

    // ⌘P ファイルファインダ。全ファイル列挙は背景（大リポジトリの walk / remote RPC で UI を止めない）。
}

/// トーストに出す名前（パスの末尾）。
fn file_label(path: &Path) -> String {
    path.file_name()
        .map(|name| name.to_string_lossy().to_string())
        .unwrap_or_else(|| path.display().to_string())
}

/// 取り消しが済んだ時のトースト（何を戻したか）。
fn undo_done_message(step: &[FileOperation]) -> String {
    match step {
        [FileOperation::Created { path }] => {
            i18n::t!("explorer.undid_create", "name" => file_label(path))
        }
        [FileOperation::Moved { from, .. }] => {
            i18n::t!("explorer.undid_move", "name" => file_label(from))
        }
        [FileOperation::Trashed { original, .. }] => {
            i18n::t!("explorer.undid_trash", "name" => file_label(original))
        }
        _ => i18n::t!("explorer.undid_many", "n" => step.len()),
    }
}

/// 取り消せなかった時のトースト（なぜ戻せないか）。
fn undo_error_message(error: &UndoError) -> String {
    match error {
        UndoError::TrashLocationUnknown { original } => {
            i18n::t!("explorer.undo_trash_unknown", "name" => file_label(original))
        }
        UndoError::MissingFromTrash { original } => {
            i18n::t!("explorer.undo_not_in_trash", "name" => file_label(original))
        }
        UndoError::DestinationExists { path } => {
            i18n::t!("explorer.undo_exists", "name" => file_label(path))
        }
        UndoError::SourceMissing { path } => {
            i18n::t!("explorer.undo_missing", "name" => file_label(path))
        }
        UndoError::NotEmpty { path } => {
            i18n::t!("explorer.undo_not_empty", "name" => file_label(path))
        }
        UndoError::Io(error) => i18n::t!("explorer.undo_failed", "error" => format!("{error:#}")),
    }
}

/// エクスプローラのファイルを押した時の開き方（[`Workspace::click_explorer_file`]）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ExplorerFileClick {
    /// プレビュータブ（O26）。
    Preview,
    /// OS の既定のアプリ（Finder と同じ手癖）。
    DefaultApp,
    /// 普通のタブ（プレビューを外す）。
    Keep,
}

/// 押した回数から開き方を決める。1 回目 = プレビュー・ダブルクリック = 既定のアプリ（この Mac の
/// ファイルだけ）。SSH 先のファイルのダブルクリックと 3 回目以降は普通のタブ（連打でアプリを重ねない）。
/// 命名の入力欄の文字の大きさ（行高はこれに比例して約 20px・入力欄の枠ごとツリーの行に収まる）。
pub(crate) const NAMING_FONT_SIZE: f32 = 11.5;

/// 命名を始める時に選んでおく範囲（byte）。ファイルは拡張子の前まで（`report.final.md` → `report.final`・
/// `.env` のような点で始まる名前は全体）、フォルダは全体。新規（空）は何も選ばない。
fn rename_selection(name: &str, is_dir: bool) -> std::ops::Range<usize> {
    if is_dir {
        return 0..name.len();
    }
    match name.rfind('.') {
        Some(dot) if dot > 0 => 0..dot,
        _ => 0..name.len(),
    }
}

fn explorer_file_click(click_count: usize, is_local: bool) -> ExplorerFileClick {
    match click_count {
        0 | 1 => ExplorerFileClick::Preview,
        2 if is_local => ExplorerFileClick::DefaultApp,
        _ => ExplorerFileClick::Keep,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_double_click_opens_the_default_app_only_for_local_files() {
        assert_eq!(explorer_file_click(1, true), ExplorerFileClick::Preview);
        assert_eq!(explorer_file_click(2, true), ExplorerFileClick::DefaultApp);
        assert_eq!(
            explorer_file_click(2, false),
            ExplorerFileClick::Keep,
            "SSH 先のファイルは普通のタブ"
        );
        assert_eq!(
            explorer_file_click(3, true),
            ExplorerFileClick::Keep,
            "連打でアプリを重ねない"
        );
    }

    /// ⌥⌘C: エクスプローラにフォーカスがある時・ファイルを押した直後は、選んでいる項目のパスを
    /// コピーする（Finder と同じ）。エディタに打った後は従来どおり `path:行`。
    #[gpui::test]
    fn copy_path_key_copies_what_you_last_clicked(cx: &mut gpui::TestAppContext) {
        let root =
            std::env::temp_dir().join(format!("necoder_copy_path_key_{}", std::process::id()));
        if root.exists() {
            std::fs::remove_dir_all(&root).expect("前回の一時ディレクトリを消す");
        }
        let project = root.join("project");
        std::fs::create_dir_all(project.join("notes")).expect("一時プロジェクト");
        std::fs::write(project.join("a.txt"), "hello\n").expect("a.txt");
        let settings_path = root.join("settings.json");
        std::fs::write(&settings_path, r#"{"onboarded":true}"#).expect("settings");
        cx.update(|cx| {
            settings::init(Some(settings_path), None, cx);
            let bindings = keymap_core::load_bindings(keymap_core::DEFAULT_KEYMAP_JSON, cx)
                .expect("既定 keymap がロードできる");
            cx.bind_keys(bindings);
        });
        let (workspace, cx) = cx.add_window_view(|_window, cx| {
            Workspace::new(vec![project.clone()], Theme::dark(), None, cx)
        });
        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.run_until_parked();
            cx.update(|window, cx| {
                window.draw(cx).clear(cx);
            });
            cx.run_until_parked();
        };
        workspace.update_in(cx, |workspace, _window, _cx| {
            for session in workspace.project_sessions.sessions.iter_mut() {
                session._watch = None;
                session._watch_pump = None;
            }
        });
        draw(cx);
        // Worktree は root を正規化する（/var → /private/var）ので、開いている物から組む。
        let canonical_root = workspace.read_with(cx, |workspace, _cx| {
            workspace
                .active_worktree()
                .map(|worktree| worktree.root().to_path_buf())
                .expect("プロジェクトが開いている")
        });
        let clipboard = |cx: &mut gpui::VisualTestContext| {
            cx.update(|_window, cx| cx.read_from_clipboard().and_then(|item| item.text()))
        };

        // ① フォルダを押した後（フォーカスはエクスプローラ）。
        let folder = canonical_root.join("notes");
        workspace.update_in(cx, |workspace, window, cx| {
            workspace.select_explorer_entry(folder.clone());
            workspace.focus_explorer(window, cx);
        });
        draw(cx);
        cx.simulate_keystrokes("cmd-alt-c");
        assert_eq!(clipboard(cx), Some(folder.display().to_string()));

        // ② ファイルを押した直後（開いたエディタへフォーカスが移っている）も、そのファイルのパス。
        let file = canonical_root.join("a.txt");
        workspace.update_in(cx, |workspace, window, cx| {
            workspace.click_explorer_file(file.clone(), 1, true, window, cx);
        });
        draw(cx);
        cx.simulate_keystrokes("cmd-alt-c");
        assert_eq!(clipboard(cx), Some(file.display().to_string()));

        // ③ エディタに打った後は、従来どおり `path:行`。
        cx.simulate_input("x");
        draw(cx);
        cx.simulate_keystrokes("cmd-alt-c");
        assert_eq!(clipboard(cx).as_deref(), Some("a.txt:1"));

        let _ = std::fs::remove_dir_all(&root);
    }

    /// 空のプロジェクト（`name` の一時ディレクトリ）を開いた窓。監視は止め、1 回描いてある。
    fn open_empty_project<'a>(
        name: &str,
        cx: &'a mut gpui::TestAppContext,
    ) -> (
        PathBuf,
        PathBuf,
        Entity<Workspace>,
        &'a mut gpui::VisualTestContext,
    ) {
        let root = std::env::temp_dir().join(format!("{name}_{}", std::process::id()));
        if root.exists() {
            std::fs::remove_dir_all(&root).expect("前回の一時ディレクトリを消す");
        }
        let project = root.join("project");
        std::fs::create_dir_all(&project).expect("空のプロジェクト");
        let settings_path = root.join("settings.json");
        std::fs::write(&settings_path, r#"{"onboarded":true}"#).expect("settings");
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
            for session in workspace.project_sessions.sessions.iter_mut() {
                session._watch = None;
                session._watch_pump = None;
            }
        });
        draw_explorer(cx);
        // Worktree は root を正規化する（/var → /private/var）ので、開いている物から組む。
        let canonical_root = workspace.read_with(cx, |workspace, _cx| {
            workspace
                .active_worktree()
                .map(|worktree| worktree.root().to_path_buf())
                .expect("プロジェクトが開いている")
        });
        (root, canonical_root, workspace, cx)
    }

    fn draw_explorer(cx: &mut gpui::VisualTestContext) {
        cx.run_until_parked();
        cx.update(|window, cx| {
            window.draw(cx).clear(cx);
        });
        cx.run_until_parked();
    }

    fn right_click(position: Point<gpui::Pixels>, cx: &mut gpui::VisualTestContext) {
        cx.simulate_mouse_down(position, MouseButton::Right, gpui::Modifiers::none());
        cx.simulate_mouse_up(position, MouseButton::Right, gpui::Modifiers::none());
        draw_explorer(cx);
    }

    /// 開いている右クリックメニューの (対象, 余白のメニューか)。
    fn open_menu(
        workspace: &Entity<Workspace>,
        cx: &mut gpui::VisualTestContext,
    ) -> Option<(PathBuf, bool)> {
        workspace.read_with(cx, |workspace, cx| {
            workspace
                .explorer_context_menu(cx)
                .map(|menu| (menu.path, menu.background))
        })
    }

    /// 行を右クリックすると、メニューを開く前にその行が選ばれる（2026-11-29 本人要望: 前に選んでいた
    /// 行が選ばれたままで、どの項目へのメニューか分かりにくかった）。開きはしない。
    #[gpui::test]
    fn right_clicking_a_row_selects_it_before_the_menu(cx: &mut gpui::TestAppContext) {
        let (root, canonical_root, workspace, cx) =
            open_empty_project("necoder_right_click_select", cx);
        let first = canonical_root.join("a.txt");
        let second = canonical_root.join("b.txt");
        std::fs::write(&first, "a").expect("a.txt");
        std::fs::write(&second, "b").expect("b.txt");
        workspace.update_in(cx, |workspace, _window, cx| {
            let active = workspace.project_sessions.active;
            if let Some(slot) = workspace.project_sessions.slot_mut(active) {
                slot.explorer.selection.select_only(first.clone());
            }
            workspace.refresh_active_explorer(cx);
        });
        draw_explorer(cx);
        let selected = |cx: &mut gpui::VisualTestContext| {
            workspace.read_with(cx, |workspace, _cx| {
                workspace
                    .active_slot()
                    .and_then(|slot| slot.explorer.selection.primary().cloned())
            })
        };
        assert_eq!(selected(cx), Some(first.clone()));

        // 2 行目（b.txt）を右クリック。
        let second_row = gpui::point(
            px(RAIL_WIDTH + 60.),
            px(TITLEBAR_HEIGHT + 28. + ROW_HEIGHT + ROW_HEIGHT / 2. + 2.),
        );
        right_click(second_row, cx);
        assert_eq!(open_menu(&workspace, cx), Some((second.clone(), false)));
        assert_eq!(selected(cx), Some(second.clone()), "右クリックした行が選ばれる");
        let tabs = workspace.read_with(cx, |workspace, _cx| workspace.tabs.len());
        assert_eq!(tabs, 0, "右クリックでは開かない");

        let _removed = std::fs::remove_dir_all(&root);
    }

    /// メニューの「新規フォルダ」をマウスで押し、`name` を打って ⏎（入力欄にフォーカスがあること）。
    fn create_folder_from_menu(
        workspace: &Entity<Workspace>,
        name: &str,
        cx: &mut gpui::VisualTestContext,
    ) {
        let item = cx
            .debug_bounds("ctx-new-dir")
            .expect("メニューに「新規フォルダ」が出ている");
        cx.simulate_click(item.center(), gpui::Modifiers::none());
        draw_explorer(cx);
        workspace.update_in(cx, |workspace, window, cx| {
            assert!(
                workspace.explorer_context_menu(cx).is_none(),
                "項目を押したらメニューは閉じる"
            );
            let naming = workspace.explorer_naming(cx).expect("名前の入力が始まる");
            assert_eq!(naming.kind, NamingKind::NewDir);
            assert!(
                naming.focus.is_focused(window),
                "入力欄にフォーカスが無い＝打った名前が入らない"
            );
        });
        cx.simulate_input(name);
        cx.simulate_keystrokes("enter");
        draw_explorer(cx);
    }

    /// 開けなかった「フォルダーを開く」は、押して何も起きないのではなく理由を画面に出す。無いものを開こうと
    /// した時と、起動した後に `xdg-open` が失敗で終わった時の両方。
    #[gpui::test]
    async fn a_folder_that_cannot_be_opened_says_why(cx: &mut gpui::TestAppContext) {
        // 開く処理は本物のスレッドと子プロセスで動く。
        cx.executor().allow_parking();
        let (root, canonical_root, workspace, cx) =
            open_empty_project("necoder_reveal_missing", cx);
        workspace.update(cx, |workspace, cx| {
            workspace.reveal_in_finder(&canonical_root.join("消えた メモ.txt"), cx);
        });
        cx.condition(&workspace, |workspace, _cx| {
            workspace
                .notifications
                .toasts
                .iter()
                .any(|toast| toast.text.contains("消えた メモ.txt"))
        })
        .await;

        #[cfg(unix)]
        {
            let mut opener = std::process::Command::new("sh");
            opener.args(["-c", "exit 4", "sh"]);
            let opening = project::FolderOpening::new(opener, &canonical_root);
            workspace.update(cx, |workspace, cx| workspace.run_folder_opening(opening, cx));
            cx.condition(&workspace, |workspace, _cx| {
                workspace
                    .notifications
                    .toasts
                    .iter()
                    .any(|toast| toast.text.contains("起動できない"))
            })
            .await;
        }
        let _removed = std::fs::remove_dir_all(&root);
    }

    /// 空のフォルダ（行が 1 つも無い）でも、ツリーの余白を右クリックするとルートのメニューが出て、
    /// マウスだけで「新規フォルダ」→ 名前を打って ⏎ まで行ける（2026-10-05 本人要望）。行の右クリックは
    /// 行のメニューのまま（外側の余白のメニューで上書きされない）。
    #[gpui::test]
    fn right_clicking_the_blank_of_an_empty_tree_offers_new_folder(cx: &mut gpui::TestAppContext) {
        let (root, canonical_root, workspace, cx) =
            open_empty_project("necoder_blank_menu_tree", cx);
        let has_rows = workspace.read_with(cx, |workspace, _cx| {
            workspace
                .active_slot()
                .is_some_and(|slot| !slot.explorer.rows.is_empty())
        });
        assert!(!has_rows, "空のフォルダから始める");

        let blank = gpui::point(px(RAIL_WIDTH + 60.), px(TITLEBAR_HEIGHT + 200.));
        right_click(blank, cx);
        assert_eq!(
            open_menu(&workspace, cx),
            Some((canonical_root.clone(), true)),
            "余白の右クリックでルートのメニューが出る"
        );
        let explorer_focused = workspace.update_in(cx, |workspace, window, _cx| {
            workspace.chrome.explorer_focus.is_focused(window)
        });
        assert!(
            explorer_focused,
            "右クリックでフォーカスがエクスプローラへ移る"
        );
        for item in ["ctx-new-file", "ctx-reveal", "ctx-copy"] {
            assert!(
                cx.debug_bounds(item).is_some(),
                "余白のメニューに {item} が無い"
            );
        }
        for item in ["ctx-rename", "ctx-duplicate", "ctx-trash", "ctx-open-here"] {
            assert!(
                cx.debug_bounds(item).is_none(),
                "余白のメニューに項目そのものへの操作 {item} が出ている"
            );
        }

        create_folder_from_menu(&workspace, "assets", cx);
        let assets = canonical_root.join("assets");
        assert!(assets.is_dir(), "打った名前でフォルダができる");
        let rows = workspace.read_with(cx, |workspace, _cx| {
            workspace
                .active_slot()
                .map(|slot| {
                    slot.explorer
                        .rows
                        .iter()
                        .map(|row| row.path.clone())
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default()
        });
        assert_eq!(rows, vec![assets.clone()], "作ったフォルダがツリーに出る");

        // 余白は下の方を押すことが多い。窓の下端の近くでも、メニューは窓の中へ押し戻される。
        let viewport = cx.update(|window, _cx| window.viewport_size());
        right_click(
            gpui::point(px(RAIL_WIDTH + 60.), viewport.height - px(80.)),
            cx,
        );
        assert_eq!(
            open_menu(&workspace, cx),
            Some((canonical_root.clone(), true))
        );
        let last_item = cx
            .debug_bounds("ctx-copy")
            .expect("余白のメニューに「パスをコピー」");
        assert!(
            last_item.bottom() <= viewport.height,
            "メニューが窓の下で切れている: {last_item:?} / {viewport:?}"
        );

        // 行の右クリックは行のメニュー（余白のメニューに上書きされない）。
        let first_row = gpui::point(
            px(RAIL_WIDTH + 60.),
            px(TITLEBAR_HEIGHT + 28. + ROW_HEIGHT / 2. + 2.),
        );
        right_click(first_row, cx);
        assert_eq!(open_menu(&workspace, cx), Some((assets.clone(), false)));

        // 行のメニューの「名前を変更…」もマウスで押して打てる（メニューの押下が下へ通らない）。
        let rename = cx
            .debug_bounds("ctx-rename")
            .expect("行のメニューに「名前を変更…」");
        cx.simulate_click(rename.center(), gpui::Modifiers::none());
        draw_explorer(cx);
        let rename_focused = workspace.update_in(cx, |workspace, window, cx| {
            workspace
                .explorer_naming(cx)
                .is_some_and(|naming| naming.focus.is_focused(window))
        });
        assert!(rename_focused, "名前の変更の入力欄にフォーカスが無い");
        // フォルダは名前全体を選んで始まる。End でキャレットを末尾へ動かしてから足す。
        cx.simulate_keystrokes("end");
        cx.simulate_input("2");
        cx.simulate_keystrokes("enter");
        draw_explorer(cx);
        assert!(
            canonical_root.join("assets2").is_dir() && !assets.exists(),
            "打った名前に変わる"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    /// 名前の入力欄はキャレットを動かせる（2026-11-28 本人指摘: 以前は末尾に足す・消すしかできず、
    /// 複製した `name copy.ext` を直すのに全部消して打ち直していた）。ファイルの名前の変更は拡張子の
    /// 前までを選んで始まり、打てばそこだけが置き換わる。矢印キーで選択を解いて途中にも打てる。
    #[gpui::test]
    fn renaming_starts_with_the_stem_selected_and_the_caret_moves(cx: &mut gpui::TestAppContext) {
        let (root, canonical_root, workspace, cx) =
            open_empty_project("necoder_rename_caret", cx);
        let copy = canonical_root.join("report copy.md");
        std::fs::write(&copy, "# report
").expect("複製したファイル");
        let rename = |path: PathBuf, cx: &mut gpui::VisualTestContext| {
            workspace.update_in(cx, |workspace, window, cx| {
                workspace.refresh_active_explorer(cx);
                workspace.start_naming(NamingKind::Rename, path, false, window, cx);
            });
            draw_explorer(cx);
        };

        // 拡張子の前（`report copy`）が選ばれている → 打つとそこだけ置き換わる。
        rename(copy.clone(), cx);
        cx.simulate_input("report");
        cx.simulate_keystrokes("enter");
        draw_explorer(cx);
        let renamed = canonical_root.join("report.md");
        assert!(renamed.is_file() && !copy.exists(), "拡張子は残って名前だけ変わる");

        // ← で選択を解いて先頭へ → 途中（先頭）に打てる。
        rename(renamed.clone(), cx);
        cx.simulate_keystrokes("left");
        cx.simulate_input("my-");
        cx.simulate_keystrokes("enter");
        draw_explorer(cx);
        assert!(
            canonical_root.join("my-report.md").is_file() && !renamed.exists(),
            "キャレットを動かした位置に打てる"
        );

        // Esc は取り消し（名前は変わらず、入力欄も消える）。
        rename(canonical_root.join("my-report.md"), cx);
        cx.simulate_input("x");
        cx.simulate_keystrokes("escape");
        draw_explorer(cx);
        let state = workspace.read_with(cx, |workspace, cx| {
            (
                workspace.explorer_naming(cx).is_none(),
                workspace.chrome.explorer_naming_input.is_none(),
            )
        });
        assert_eq!(state, (true, true), "Esc で命名が閉じる");
        assert!(canonical_root.join("my-report.md").is_file(), "取り消しでは変えない");

        let _removed = std::fs::remove_dir_all(&root);
    }

    /// 名前の入力中にほかを押して入力欄からフォーカスが外れたら、Enter と同じく確定する
    /// （2026-11-29 本人要望）。Esc の取り消しは、その後でフォーカスが動いても確定しない。名前を
    /// 変えずに外れた名前の変更は、失敗の知らせを出さずに閉じる。
    #[gpui::test]
    fn leaving_the_name_field_commits_like_enter(cx: &mut gpui::TestAppContext) {
        let (root, canonical_root, workspace, cx) = open_empty_project("necoder_naming_blur", cx);
        // フォーカスの出入りは、窓が前にある時だけ届く（本物の窓で押す時は必ず前にある）。
        cx.update(|window, _cx| window.activate_window());
        let notes = canonical_root.join("notes.txt");
        std::fs::write(&notes, "x").expect("ファイル");
        // 新規はフォルダ（プロジェクトのルート）の中に作る＝ is_dir を立てて渡す。
        let start = |kind: NamingKind, base: PathBuf, cx: &mut gpui::VisualTestContext| {
            let is_dir = base.is_dir();
            workspace.update_in(cx, |workspace, window, cx| {
                workspace.refresh_active_explorer(cx);
                workspace.start_naming(kind, base, is_dir, window, cx);
            });
            draw_explorer(cx);
        };
        // フォーカスをエクスプローラ（ほかの行を押した時に付く所）へ移す。
        let leave = |cx: &mut gpui::VisualTestContext| {
            workspace.update_in(cx, |workspace, window, cx| {
                let handle = workspace.chrome.explorer_focus.clone();
                window.focus(&handle, cx);
            });
            draw_explorer(cx);
        };
        let naming_open = |cx: &mut gpui::VisualTestContext| {
            workspace.read_with(cx, |workspace, cx| workspace.explorer_naming(cx).is_some())
        };

        // 名前の変更: 拡張子の前を打ち替えて、外へ → 確定。
        start(NamingKind::Rename, notes.clone(), cx);
        cx.simulate_input("memo");
        leave(cx);
        let memo = canonical_root.join("memo.txt");
        assert!(memo.is_file() && !notes.exists(), "外れたら Enter と同じく確定する");
        assert!(!naming_open(cx), "確定したら入力欄は閉じる");

        // 新規ファイル: 打って外へ → 作られる。
        start(NamingKind::NewFile, canonical_root.clone(), cx);
        cx.simulate_input("todo.md");
        leave(cx);
        assert!(canonical_root.join("todo.md").is_file(), "新規も外れたら作る");

        // Esc で取り消した後にフォーカスが動いても作らない。
        start(NamingKind::NewFile, canonical_root.clone(), cx);
        cx.simulate_input("canceled.md");
        cx.simulate_keystrokes("escape");
        draw_explorer(cx);
        leave(cx);
        assert!(!canonical_root.join("canceled.md").exists(), "取り消しは確定にならない");

        // 名前を変えずに外れた: 何も起きず、失敗の知らせも出ない。
        let toasts_before =
            workspace.read_with(cx, |workspace, _cx| workspace.notifications.toasts.len());
        start(NamingKind::Rename, memo.clone(), cx);
        leave(cx);
        let toasts_after =
            workspace.read_with(cx, |workspace, _cx| workspace.notifications.toasts.len());
        assert!(memo.is_file(), "名前はそのまま");
        assert_eq!(toasts_after, toasts_before, "変えていないのに失敗の知らせを出さない");
        assert!(!naming_open(cx));

        let _removed = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn rename_starts_with_the_name_before_the_extension() {
        assert_eq!(rename_selection("report copy.md", false), 0..11);
        assert_eq!(rename_selection("archive.tar.gz", false), 0..11);
        // 点で始まる名前・拡張子の無い名前・フォルダは全体。
        assert_eq!(rename_selection(".env", false), 0..4);
        assert_eq!(rename_selection("Makefile", false), 0..8);
        assert_eq!(rename_selection("assets.v2", true), 0..9);
        assert_eq!(rename_selection("", false), 0..0);
    }

    /// アイコン表示・カラム表示でも余白の右クリックが効き、アイコン表示では名前の入力がセルに出て
    /// 打てる（入力はツリーにしか無かった）。カラムの余白は、その段のフォルダが対象。
    #[gpui::test]
    fn icons_and_columns_offer_the_blank_menu_too(cx: &mut gpui::TestAppContext) {
        let (root, canonical_root, workspace, cx) =
            open_empty_project("necoder_blank_menu_views", cx);
        workspace.update_in(cx, |workspace, _window, cx| {
            workspace.set_explorer_view(ExplorerView::Icons, cx)
        });
        draw_explorer(cx);
        let blank = gpui::point(px(RAIL_WIDTH + 60.), px(TITLEBAR_HEIGHT + 200.));
        right_click(blank, cx);
        assert_eq!(
            open_menu(&workspace, cx),
            Some((canonical_root.clone(), true)),
            "アイコン表示の余白 = 現在フォルダのメニュー"
        );
        create_folder_from_menu(&workspace, "docs", cx);
        let docs = canonical_root.join("docs");
        assert!(
            docs.is_dir(),
            "アイコン表示でも打った名前でフォルダができる"
        );

        // カラム表示で docs に入る: [ルート | docs] の 2 段。docs の段の余白 = docs、段より右も docs。
        workspace.update_in(cx, |workspace, _window, cx| {
            workspace.set_explorer_view(ExplorerView::Columns, cx);
            workspace.enter_dir(docs.clone(), cx);
        });
        draw_explorer(cx);
        right_click(
            gpui::point(px(RAIL_WIDTH + 150. + 60.), px(TITLEBAR_HEIGHT + 200.)),
            cx,
        );
        assert_eq!(open_menu(&workspace, cx), Some((docs.clone(), true)));
        right_click(
            gpui::point(px(RAIL_WIDTH + 60.), px(TITLEBAR_HEIGHT + 200.)),
            cx,
        );
        assert_eq!(
            open_menu(&workspace, cx),
            Some((canonical_root.clone(), true)),
            "手前の段の余白はその段のフォルダ"
        );
        right_click(
            gpui::point(px(RAIL_WIDTH + 300. + 60.), px(TITLEBAR_HEIGHT + 200.)),
            cx,
        );
        assert_eq!(
            open_menu(&workspace, cx),
            Some((docs, true)),
            "段より右は現在フォルダ"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    /// ツリーの `index` 行目（0 始まり）の真ん中あたり。
    fn tree_row_point(index: usize) -> Point<gpui::Pixels> {
        gpui::point(
            px(RAIL_WIDTH + 60.),
            px(TITLEBAR_HEIGHT + 28. + ROW_HEIGHT * index as f32 + ROW_HEIGHT / 2. + 2.),
        )
    }

    fn selection_of(
        workspace: &Entity<Workspace>,
        cx: &mut gpui::VisualTestContext,
    ) -> explorer::Selection {
        workspace.read_with(cx, |workspace, _cx| {
            workspace
                .active_slot()
                .map(|slot| slot.explorer.selection.clone())
                .unwrap_or_default()
        })
    }

    fn set_selection(
        workspace: &Entity<Workspace>,
        paths: Vec<PathBuf>,
        cx: &mut gpui::VisualTestContext,
    ) {
        workspace.update_in(cx, |workspace, window, cx| {
            let active = workspace.project_sessions.active;
            if let Some(slot) = workspace.project_sessions.slot_mut(active) {
                slot.explorer.selection.select_all(paths);
            }
            workspace.focus_explorer(window, cx);
            cx.notify();
        });
        draw_explorer(cx);
    }

    /// ⌘（Windows は Ctrl）+クリック = 足す / 外す・Shift+クリック = 起点から見えている行の並びで範囲
    /// （閉じたフォルダの中は入らない・起点は動かない）・普通のクリック = 1 件・Esc = 1 件へ戻してから
    /// 作業面へ・プロジェクトの切り替え = 解除。修飾キー付きのクリックではファイルを開かない。
    #[gpui::test]
    fn clicks_with_modifiers_select_many_rows(cx: &mut gpui::TestAppContext) {
        let root = std::env::temp_dir().join(format!(
            "necoder_explorer_multi_select_{}",
            std::process::id()
        ));
        if root.exists() {
            std::fs::remove_dir_all(&root).expect("前回の一時ディレクトリを消す");
        }
        let first_project = root.join("first");
        let second_project = root.join("second");
        std::fs::create_dir_all(first_project.join("dir")).expect("一時プロジェクト");
        std::fs::create_dir_all(&second_project).expect("2 つ目のプロジェクト");
        std::fs::write(first_project.join("dir/inner.txt"), "i").expect("inner.txt");
        for name in ["a.txt", "b.txt", "c.txt"] {
            std::fs::write(first_project.join(name), name).expect("ファイル");
        }
        let settings_path = root.join("settings.json");
        std::fs::write(&settings_path, r#"{"onboarded":true}"#).expect("settings");
        cx.update(|cx| {
            settings::init(Some(settings_path), None, cx);
            let bindings = keymap_core::load_bindings(keymap_core::DEFAULT_KEYMAP_JSON, cx)
                .expect("既定 keymap がロードできる");
            cx.bind_keys(bindings);
        });
        let (workspace, cx) = cx.add_window_view(|_window, cx| {
            Workspace::new(
                vec![first_project.clone(), second_project.clone()],
                Theme::dark(),
                None,
                cx,
            )
        });
        workspace.update_in(cx, |workspace, _window, _cx| {
            for session in workspace.project_sessions.sessions.iter_mut() {
                session._watch = None;
                session._watch_pump = None;
            }
        });
        draw_explorer(cx);
        let canonical_root = workspace.read_with(cx, |workspace, _cx| {
            workspace
                .active_worktree()
                .map(|worktree| worktree.root().to_path_buf())
                .expect("プロジェクトが開いている")
        });
        // 行: 0 = dir（閉じている）, 1 = a.txt, 2 = b.txt, 3 = c.txt
        let dir = canonical_root.join("dir");
        let [a, b, c] = ["a.txt", "b.txt", "c.txt"].map(|name| canonical_root.join(name));
        let tab_count = |cx: &mut gpui::VisualTestContext| {
            workspace.read_with(cx, |workspace, _cx| workspace.tabs.len())
        };
        let secondary = cx.update(|_window, cx| gpui::Modifiers::secondary_key(cx));
        let shift = gpui::Modifiers::shift();

        // 普通のクリック = 1 件（ファイルは開く）。
        cx.simulate_click(tree_row_point(1), gpui::Modifiers::none());
        draw_explorer(cx);
        assert_eq!(
            selection_of(&workspace, cx).paths(),
            std::slice::from_ref(&a)
        );
        let tabs_after_open = tab_count(cx);

        // ⌘+クリックで足す（開かない）。
        cx.simulate_click(tree_row_point(3), secondary);
        draw_explorer(cx);
        let selection = selection_of(&workspace, cx);
        assert_eq!(selection.paths(), &[a.clone(), c.clone()]);
        assert_eq!(selection.anchor(), Some(&c), "起点は ⌘+クリックした項目");
        assert_eq!(tab_count(cx), tabs_after_open, "⌘+クリックでは開かない");

        // Shift+クリック（起点 c → dir）= 見えている行の並び。閉じた dir の中身は入らない。
        cx.simulate_click(tree_row_point(0), shift);
        draw_explorer(cx);
        let selection = selection_of(&workspace, cx);
        assert_eq!(selection.len(), 4);
        for path in [&dir, &a, &b, &c] {
            assert!(selection.contains(path), "{path:?} が範囲に入っていない");
        }
        assert!(
            !selection.contains(&dir.join("inner.txt")),
            "閉じたフォルダの中は入らない"
        );
        assert_eq!(
            selection.anchor(),
            Some(&c),
            "Shift+クリックで起点は動かない"
        );
        let expanded = workspace.read_with(cx, |workspace, _cx| {
            workspace
                .active_slot()
                .is_some_and(|slot| slot.explorer.expanded.contains(&dir))
        });
        assert!(!expanded, "Shift+クリックではフォルダを開閉しない");

        // 続けて Shift+クリック = 同じ起点から選び直す。
        cx.simulate_click(tree_row_point(2), shift);
        draw_explorer(cx);
        let selection = selection_of(&workspace, cx);
        assert_eq!(selection.in_row_order(&[]).len(), 2);
        assert!(selection.contains(&b) && selection.contains(&c));
        assert_eq!(tab_count(cx), tabs_after_open, "Shift+クリックでは開かない");

        // ⌘+クリックで外す。
        cx.simulate_click(tree_row_point(3), secondary);
        draw_explorer(cx);
        assert_eq!(
            selection_of(&workspace, cx).paths(),
            std::slice::from_ref(&b)
        );

        // Esc: 複数なら 1 件に戻す（フォーカスはエクスプローラのまま）。次の Esc で作業面へ。
        cx.simulate_click(tree_row_point(1), secondary);
        draw_explorer(cx);
        assert_eq!(selection_of(&workspace, cx).len(), 2);
        cx.simulate_keystrokes("escape");
        draw_explorer(cx);
        assert_eq!(
            selection_of(&workspace, cx).paths(),
            std::slice::from_ref(&a)
        );
        let focused = workspace.update_in(cx, |workspace, window, _cx| {
            workspace.chrome.explorer_focus.is_focused(window)
        });
        assert!(focused, "1 回目の Esc は選択だけを戻す");
        cx.simulate_keystrokes("escape");
        draw_explorer(cx);
        let focused = workspace.update_in(cx, |workspace, window, _cx| {
            workspace.chrome.explorer_focus.is_focused(window)
        });
        assert!(!focused, "2 回目の Esc で作業面へ戻る");

        // 普通のクリックは 1 件に戻す（フォルダは開閉する）。
        set_selection(&workspace, vec![a.clone(), b.clone(), c.clone()], cx);
        cx.simulate_click(tree_row_point(0), gpui::Modifiers::none());
        draw_explorer(cx);
        assert_eq!(
            selection_of(&workspace, cx).paths(),
            std::slice::from_ref(&dir)
        );

        // プロジェクトを切り替えたら解除する（戻っても前の複数選択は残らない）。
        set_selection(&workspace, vec![a.clone(), b.clone()], cx);
        workspace.update_in(cx, |workspace, window, cx| {
            workspace.switch_project(1, window, cx)
        });
        draw_explorer(cx);
        assert!(
            selection_of(&workspace, cx).is_empty(),
            "行き先は何も選んでいない"
        );
        workspace.update_in(cx, |workspace, window, cx| {
            workspace.switch_project(0, window, cx)
        });
        draw_explorer(cx);
        assert!(
            selection_of(&workspace, cx).len() <= 1,
            "戻った時に前の複数選択が残っている"
        );

        let _removed = std::fs::remove_dir_all(&root);
    }

    /// 選んでいない行の右クリック = その行だけを選んでメニュー。選んでいる行の右クリック = 選択は
    /// そのままで、複製・ゴミ箱は選んでいる全部（フォルダの中身はフォルダごと）。新規作成は選択を
    /// 解除してから。手元の複製・ゴミ箱（⌘⌫ / Delete）は ⌘Z の 1 手で全部戻る。⌥⌘C は 2 件以上なら
    /// 全部のパスを 1 行ずつ。名前の入力中の ⌘⌫ / Delete は文字の削除のまま。
    #[gpui::test]
    fn the_menu_and_keys_act_on_every_selected_row(cx: &mut gpui::TestAppContext) {
        let (root, canonical_root, workspace, cx) =
            open_empty_project("necoder_explorer_multi_menu", cx);
        // 本物のゴミ箱（Windows のごみ箱・Finder のゴミ箱）に触れない: この試験の thread のゴミ箱を
        // 一時フォルダへの移動に差し替える（移した先が分かるので ⌘Z でも戻る）。
        let trash = root.join("trash");
        project::redirect_trash_for_tests(Some(trash.clone()));
        let dir = canonical_root.join("dir");
        let inner = dir.join("inner.txt");
        let a = canonical_root.join("a.txt");
        let b = canonical_root.join("b.txt");
        std::fs::create_dir_all(&dir).expect("dir");
        std::fs::write(&inner, "inner").expect("inner.txt");
        std::fs::write(&a, "a").expect("a.txt");
        std::fs::write(&b, "b").expect("b.txt");
        workspace.update_in(cx, |workspace, _window, cx| {
            workspace.refresh_active_explorer(cx);
            workspace.toggle_dir(dir.clone(), cx);
        });
        draw_explorer(cx);
        // 行: 0 = dir（開いている）, 1 = dir/inner.txt, 2 = a.txt, 3 = b.txt
        let menu_targets = |cx: &mut gpui::VisualTestContext| {
            workspace.read_with(cx, |workspace, cx| {
                workspace
                    .explorer_context_menu(cx)
                    .map(|menu| (menu.path, menu.targets))
            })
        };

        // 選んでいない行（b）の右クリック = その行だけ。
        set_selection(&workspace, vec![dir.clone(), inner.clone(), a.clone()], cx);
        right_click(tree_row_point(3), cx);
        assert_eq!(menu_targets(cx), Some((b.clone(), vec![b.clone()])));
        assert_eq!(
            selection_of(&workspace, cx).paths(),
            std::slice::from_ref(&b)
        );

        // 選んでいる行（a）の右クリック = 選択はそのまま・対象は選んでいる全部（行の並び）。
        set_selection(&workspace, vec![a.clone(), dir.clone(), inner.clone()], cx);
        right_click(tree_row_point(2), cx);
        assert_eq!(
            menu_targets(cx),
            Some((a.clone(), vec![dir.clone(), inner.clone(), a.clone()]))
        );
        assert_eq!(selection_of(&workspace, cx).len(), 3, "選択はそのまま");

        // 「新規ファイル」は選択を解除してから始める。
        let new_file = cx.debug_bounds("ctx-new-file").expect("新規ファイル");
        cx.simulate_click(new_file.center(), gpui::Modifiers::none());
        draw_explorer(cx);
        assert!(
            selection_of(&workspace, cx).is_empty(),
            "新規作成は選択を解除する"
        );
        cx.simulate_keystrokes("escape");
        draw_explorer(cx);

        // 複製（dir と中身と a）: dir は中身ごと 1 回・中身を二重に複製しない。できた複製を選ぶ。
        set_selection(&workspace, vec![dir.clone(), inner.clone(), a.clone()], cx);
        right_click(tree_row_point(2), cx);
        let duplicate = cx.debug_bounds("ctx-duplicate").expect("複製");
        cx.simulate_click(duplicate.center(), gpui::Modifiers::none());
        draw_explorer(cx);
        let dir_copy = canonical_root.join("dir copy");
        let a_copy = canonical_root.join("a copy.txt");
        assert!(
            dir_copy.join("inner.txt").is_file(),
            "フォルダは中身ごと複製される"
        );
        assert!(a_copy.is_file());
        assert!(
            !dir.join("inner copy.txt").exists(),
            "中身を二重に複製しない"
        );
        let selection = selection_of(&workspace, cx);
        assert_eq!(selection.len(), 2);
        assert!(
            selection.contains(&dir_copy) && selection.contains(&a_copy),
            "複製を選ぶ"
        );

        // ⌘Z の 1 手で全部戻る。
        workspace.update_in(cx, |workspace, window, cx| {
            workspace.focus_explorer(window, cx)
        });
        cx.simulate_keystrokes("cmd-z");
        draw_explorer(cx);
        assert!(
            !dir_copy.exists() && !a_copy.exists(),
            "複製が 1 手で全部戻る"
        );

        // ⌥⌘C: 2 件以上なら全部のパスを 1 行ずつ（行の並び）。
        set_selection(&workspace, vec![b.clone(), a.clone()], cx);
        cx.simulate_keystrokes("cmd-alt-c");
        let clipboard =
            cx.update(|_window, cx| cx.read_from_clipboard().and_then(|item| item.text()));
        assert_eq!(
            clipboard,
            Some(format!("{}\n{}", a.display(), b.display())),
            "全部のパスを 1 行ずつ"
        );

        // ⌘⌫: 選んでいる全部（dir と中身と a）をゴミ箱へ → 選択は解除 → ⌘Z の 1 手で全部戻る。
        let history_len = |cx: &mut gpui::VisualTestContext| {
            workspace.read_with(cx, |workspace, _cx| {
                workspace
                    .active_slot()
                    .map_or(0, |slot| slot.explorer.history.len())
            })
        };
        set_selection(&workspace, vec![dir.clone(), inner.clone(), a.clone()], cx);
        let steps_before = history_len(cx);
        cx.simulate_keystrokes("cmd-backspace");
        draw_explorer(cx);
        let failures = workspace.read_with(cx, |workspace, _cx| {
            workspace
                .notifications
                .toasts
                .iter()
                .map(|toast| toast.text.to_string())
                .filter(|text| text.contains(&i18n::t!("explorer.trash_failed", "error" => "")))
                .collect::<Vec<_>>()
        });
        assert!(
            failures.is_empty(),
            "フォルダと中身を一緒に選んでも失敗しない: {failures:?}"
        );
        assert!(!dir.exists() && !a.exists(), "選んでいる全部がゴミ箱へ");
        assert!(b.exists(), "選んでいないものは残る");
        assert!(selection_of(&workspace, cx).is_empty(), "ゴミ箱の後は解除");
        assert_eq!(history_len(cx), steps_before + 1, "まとめて 1 手として積む");
        // 直前の 1 手の操作の数（見たら積み直す）。
        let last_step_len = |cx: &mut gpui::VisualTestContext| {
            workspace.update_in(cx, |workspace, _window, _cx| {
                let active = workspace.project_sessions.active;
                let slot = workspace.project_sessions.slot_mut(active)?;
                let step = slot.explorer.history.pop()?;
                let len = step.len();
                slot.explorer.history.record(step);
                Some(len)
            })
        };
        assert_eq!(
            last_step_len(cx),
            Some(2),
            "dir と a で 1 手（dir の中身は dir ごと）"
        );
        assert!(
            trash.join("0-dir/inner.txt").is_file() && trash.join("0-a.txt").is_file(),
            "差し替えたゴミ箱（一時フォルダ）へ入る＝本物のゴミ箱には入らない"
        );
        workspace.update_in(cx, |workspace, window, cx| {
            workspace.focus_explorer(window, cx)
        });
        cx.simulate_keystrokes("cmd-z");
        draw_explorer(cx);
        assert!(inner.is_file() && a.is_file(), "⌘Z の 1 手で全部戻る");

        // Delete も同じ（b だけ）→ ⌘Z で戻る。
        set_selection(&workspace, vec![b.clone()], cx);
        cx.simulate_keystrokes("delete");
        draw_explorer(cx);
        assert!(!b.exists(), "Delete でもゴミ箱へ");
        assert_eq!(last_step_len(cx), Some(1));
        workspace.update_in(cx, |workspace, window, cx| {
            workspace.focus_explorer(window, cx)
        });
        cx.simulate_keystrokes("cmd-z");
        draw_explorer(cx);
        assert!(b.is_file(), "⌘Z で戻る");

        // 名前の入力中: ⌘⌫ / Delete は入力欄の文字の削除（ファイルは消えない）。
        set_selection(&workspace, vec![a.clone(), b.clone()], cx);
        workspace.update_in(cx, |workspace, window, cx| {
            workspace.start_naming(NamingKind::Rename, a.clone(), false, window, cx)
        });
        draw_explorer(cx);
        cx.simulate_keystrokes("end");
        cx.simulate_keystrokes("cmd-backspace");
        cx.simulate_keystrokes("delete");
        draw_explorer(cx);
        let typed = workspace.read_with(cx, |workspace, cx| workspace.naming_text(cx));
        assert_eq!(typed.as_deref(), Some(""), "⌘⌫ は入力欄の行頭まで削除");
        assert!(
            a.is_file() && b.is_file(),
            "名前の入力中はファイルを消さない"
        );
        cx.simulate_keystrokes("escape");
        draw_explorer(cx);

        project::redirect_trash_for_tests(None);
        let _removed = std::fs::remove_dir_all(&root);
    }

    /// その平台の既定 keymap に差し替える（mac = `cmd-` のまま・Windows = 変換後の `ctrl-` 系）。
    fn bind_platform_keymap(
        platform: keymap_core::KeymapPlatform,
        cx: &mut gpui::VisualTestContext,
    ) {
        cx.update(|_window, cx| {
            cx.clear_key_bindings();
            let bindings =
                keymap_core::load_bindings(&keymap_core::default_keymap_json(platform), cx)
                    .expect("既定 keymap がロードできる");
            cx.bind_keys(bindings);
        });
    }

    /// ファイルの行を押すとプレビューが開き、フォーカスはエディタへ移る（押してすぐ打てる・本人の
    /// 判断で残す）。この間の Delete / ⌘⌫ はエディタのもの。エクスプローラの余白を押してフォーカスを
    /// 戻すと（選択はそのまま）、Delete（mac は ⌘⌫ も）で押したファイルがゴミ箱へ入る。Windows の
    /// keymap でも同じ・複数を選んでいれば全部・名前の入力中は文字の削除のまま（2026-11-30）。
    #[gpui::test]
    fn delete_keys_trash_the_clicked_file_with_each_platform_keymap(cx: &mut gpui::TestAppContext) {
        use keymap_core::KeymapPlatform;
        let (root, canonical_root, workspace, cx) =
            open_empty_project("necoder_explorer_delete_keys", cx);
        let trash = root.join("trash");
        project::redirect_trash_for_tests(Some(trash.clone()));
        let names = ["a.txt", "b.txt", "c.txt", "d.txt", "e.txt", "f.txt"];
        for name in names {
            std::fs::write(canonical_root.join(name), name).expect("ファイル");
        }
        workspace.update_in(cx, |workspace, _window, cx| {
            workspace.refresh_active_explorer(cx);
        });
        draw_explorer(cx);
        // (エクスプローラにフォーカス, エディタにフォーカス)
        let focus_state = |cx: &mut gpui::VisualTestContext| {
            workspace.update_in(cx, |workspace, window, cx| {
                let editor = workspace
                    .active_editor()
                    .is_some_and(|editor| editor.read(cx).focus_handle(cx).is_focused(window));
                (workspace.chrome.explorer_focus.is_focused(window), editor)
            })
        };
        // ツリーの下の余白（行の無い所）。
        let blank = gpui::point(px(RAIL_WIDTH + 60.), px(TITLEBAR_HEIGHT + 400.));

        // 1 件ずつ: 先頭の行を押す → キー → 消える（消えたら次の行が先頭に来る）。
        let cases = [
            (KeymapPlatform::MacOs, "cmd-backspace"),
            (KeymapPlatform::MacOs, "delete"),
            (KeymapPlatform::Windows, "delete"),
        ];
        for (index, (platform, key)) in cases.into_iter().enumerate() {
            bind_platform_keymap(platform, cx);
            let clicked = canonical_root.join(names[index]);
            cx.simulate_click(tree_row_point(0), gpui::Modifiers::none());
            draw_explorer(cx);
            let opened = workspace.read_with(cx, |workspace, _cx| workspace.active_tab_path());
            assert_eq!(
                opened.as_ref(),
                Some(&clicked),
                "押したファイルがプレビューで開く"
            );
            assert_eq!(
                focus_state(cx),
                (false, true),
                "{platform:?}: 押した後はエディタ（そのまま打てる）"
            );
            cx.simulate_click(blank, gpui::Modifiers::none());
            draw_explorer(cx);
            assert_eq!(
                focus_state(cx),
                (true, false),
                "{platform:?}: 余白を押すとエクスプローラへ戻る"
            );
            assert_eq!(
                selection_of(&workspace, cx).paths(),
                std::slice::from_ref(&clicked),
                "余白を押しても選択はそのまま"
            );
            cx.simulate_keystrokes(key);
            draw_explorer(cx);
            assert!(
                !clicked.exists(),
                "{platform:?} の {key} で押したファイルがゴミ箱へ"
            );
            let still_open = workspace.read_with(cx, |workspace, _cx| {
                workspace.tabs.iter().any(|tab| tab.path == clicked)
            });
            assert!(!still_open, "ゴミ箱へ入れたファイルのタブは閉じる");
        }

        // Windows: ⌃ クリックで足した全部を Delete 1 回で（⌃Z の 1 手で戻る）。
        bind_platform_keymap(KeymapPlatform::Windows, cx);
        let (d, e) = (canonical_root.join("d.txt"), canonical_root.join("e.txt"));
        cx.simulate_click(tree_row_point(0), gpui::Modifiers::none());
        draw_explorer(cx);
        let secondary = cx.update(|_window, cx| gpui::Modifiers::secondary_key(cx));
        cx.simulate_click(tree_row_point(1), secondary);
        draw_explorer(cx);
        assert_eq!(selection_of(&workspace, cx).len(), 2);
        assert!(focus_state(cx).0, "⌃ クリックはエクスプローラのまま");
        cx.simulate_keystrokes("delete");
        draw_explorer(cx);
        assert!(!d.exists() && !e.exists(), "選んでいる全部がゴミ箱へ");
        cx.simulate_keystrokes("ctrl-z");
        draw_explorer(cx);
        assert!(d.is_file() && e.is_file(), "⌃Z の 1 手で全部戻る");

        // 名前の入力中: Delete は入力欄の文字の削除（ファイルは消えない）。
        let f = canonical_root.join("f.txt");
        workspace.update_in(cx, |workspace, window, cx| {
            workspace.start_naming(NamingKind::Rename, f.clone(), false, window, cx)
        });
        draw_explorer(cx);
        cx.simulate_keystrokes("home");
        cx.simulate_keystrokes("delete");
        draw_explorer(cx);
        let typed = workspace.read_with(cx, |workspace, cx| workspace.naming_text(cx));
        assert_eq!(typed.as_deref(), Some(".txt"), "Delete は次の文字を消す");
        assert!(f.is_file(), "名前の入力中はファイルを消さない");
        cx.simulate_keystrokes("escape");
        draw_explorer(cx);

        project::redirect_trash_for_tests(None);
        let _removed = std::fs::remove_dir_all(&root);
    }

    /// 手元のファイル操作（ゴミ箱・複製・新規作成・名前の変更）は UI の処理の中では走らせず、背景の
    /// executor へ出す（ゴミ箱や大きなフォルダの複製を待って画面が固まらない・2026-11-30）。呼んだ
    /// UI の処理が返った時点ではまだディスクは変わっておらず、背景が回ってから変わる。終わった後の
    /// 取り消しの履歴（1 手）と選択の決まりは以前のまま。
    #[gpui::test]
    fn local_file_operations_run_off_the_ui_thread(cx: &mut gpui::TestAppContext) {
        let (root, canonical_root, workspace, cx) =
            open_empty_project("necoder_explorer_off_ui_thread", cx);
        let trash = root.join("trash");
        project::redirect_trash_for_tests(Some(trash.clone()));
        let a = canonical_root.join("a.txt");
        let dir = canonical_root.join("dir");
        std::fs::write(&a, "a").expect("a.txt");
        std::fs::create_dir_all(&dir).expect("dir");
        std::fs::write(dir.join("inner.txt"), "inner").expect("inner.txt");
        workspace.update_in(cx, |workspace, _window, cx| {
            workspace.refresh_active_explorer(cx);
        });
        draw_explorer(cx);
        let history_len = |cx: &mut gpui::VisualTestContext| {
            workspace.read_with(cx, |workspace, _cx| {
                workspace
                    .active_slot()
                    .map_or(0, |slot| slot.explorer.history.len())
            })
        };
        let undo = |cx: &mut gpui::VisualTestContext| {
            workspace.update_in(cx, |workspace, window, cx| {
                workspace.undo_file_operation(&UndoFileOperation, window, cx)
            });
            draw_explorer(cx);
        };

        // ゴミ箱。
        let during = workspace.update_in(cx, |workspace, window, cx| {
            workspace.trash_entries(vec![a.clone()], window, cx);
            a.exists()
        });
        assert!(during, "ゴミ箱は UI の処理の中では待たない（背景へ出した）");
        draw_explorer(cx);
        assert!(!a.exists(), "背景が回るとゴミ箱へ入る");
        assert_eq!(history_len(cx), 1);
        assert!(selection_of(&workspace, cx).is_empty(), "ゴミ箱の後は解除");
        undo(cx);
        assert!(a.is_file(), "⌘Z の 1 手で戻る");
        assert_eq!(
            selection_of(&workspace, cx).paths(),
            std::slice::from_ref(&a),
            "戻ったものを選ぶ"
        );

        // 複製（フォルダは中身ごと）。
        let dir_copy = canonical_root.join("dir copy");
        let during = workspace.update_in(cx, |workspace, window, cx| {
            workspace.duplicate_entries(vec![dir.clone()], window, cx);
            dir_copy.exists()
        });
        assert!(!during, "複製は UI の処理の中では待たない");
        draw_explorer(cx);
        assert!(
            dir_copy.join("inner.txt").is_file(),
            "背景が回ると複製できる"
        );
        assert_eq!(
            selection_of(&workspace, cx).paths(),
            std::slice::from_ref(&dir_copy),
            "複製を選ぶ"
        );
        undo(cx);
        assert!(!dir_copy.exists(), "⌘Z の 1 手で消える");

        // 新規フォルダ・名前の変更（インライン命名の確定）。
        let made = canonical_root.join("made");
        let during = workspace.update_in(cx, |workspace, window, cx| {
            workspace.start_naming(NamingKind::NewDir, canonical_root.clone(), true, window, cx);
            workspace.set_naming_text("made", cx);
            workspace.confirm_naming(window, cx);
            made.exists()
        });
        assert!(!during, "新規作成は UI の処理の中では待たない");
        draw_explorer(cx);
        assert!(made.is_dir());
        assert_eq!(
            selection_of(&workspace, cx).paths(),
            std::slice::from_ref(&made),
            "作ったものを選ぶ"
        );
        let renamed = canonical_root.join("renamed");
        let during = workspace.update_in(cx, |workspace, window, cx| {
            workspace.start_naming(NamingKind::Rename, made.clone(), true, window, cx);
            workspace.set_naming_text("renamed", cx);
            workspace.confirm_naming(window, cx);
            renamed.exists()
        });
        assert!(!during, "名前の変更は UI の処理の中では待たない");
        draw_explorer(cx);
        assert!(renamed.is_dir() && !made.exists());
        assert_eq!(
            selection_of(&workspace, cx).paths(),
            std::slice::from_ref(&renamed),
            "名前を変えたものを選ぶ"
        );
        undo(cx);
        assert!(made.is_dir() && !renamed.exists(), "⌘Z で名前が戻る");
        undo(cx);
        assert!(!made.exists(), "もう 1 回で作成も戻る");

        project::redirect_trash_for_tests(None);
        let _removed = std::fs::remove_dir_all(&root);
    }

    /// 接続先: 複数の「完全に削除…」は件数と名前の一覧で確かめる（キャンセル・Esc では消えない）。
    /// ダウンロードは保存先のフォルダを選び、同じ名前があれば 1 本も保存しない。
    #[gpui::test]
    fn remote_bulk_delete_asks_with_names_and_download_picks_a_folder(
        cx: &mut gpui::TestAppContext,
    ) {
        use crate::workspace::tests::RenderAuditHost;
        let base = std::env::temp_dir().join(format!(
            "necoder_explorer_multi_remote_{}",
            std::process::id()
        ));
        if base.exists() {
            std::fs::remove_dir_all(&base).expect("前回の一時ディレクトリを消す");
        }
        std::fs::create_dir_all(base.join("remote/logs")).expect("接続先");
        std::fs::create_dir_all(base.join("local")).expect("手元");
        let base = paths::canonicalize(&base).expect("正規化");
        let remote_root = base.join("remote");
        let local = base.join("local");
        let logs = remote_root.join("logs");
        let app_log = logs.join("app.log");
        let notes = remote_root.join("notes.txt");
        std::fs::write(&app_log, "log").expect("app.log");
        std::fs::write(&notes, "notes").expect("notes.txt");
        let settings_path = base.join("settings.json");
        std::fs::write(
            &settings_path,
            r#"{"onboarded":true,"agent_prewarm":false}"#,
        )
        .expect("settings");
        cx.update(|cx| {
            settings::init(Some(settings_path), None, cx);
            let bindings = keymap_core::load_bindings(keymap_core::DEFAULT_KEYMAP_JSON, cx)
                .expect("既定 keymap がロードできる");
            cx.bind_keys(bindings);
        });
        let host: Arc<dyn Host> = Arc::new(RenderAuditHost::new(true));
        let sources = vec![ProjectSource::new(host, remote_root.clone())];
        let (workspace, cx) = cx.add_window_view(|_window, cx| {
            Workspace::new_sources(sources, Theme::dark(), None, cx)
        });
        workspace.update_in(cx, |workspace, _window, _cx| {
            for session in workspace.project_sessions.sessions.iter_mut() {
                session._watch = None;
                session._watch_pump = None;
            }
        });
        draw_explorer(cx);
        workspace.update_in(cx, |workspace, _window, cx| {
            workspace.toggle_dir(logs.clone(), cx)
        });
        draw_explorer(cx);
        // 行: 0 = logs（開いている）, 1 = logs/app.log, 2 = notes.txt
        let confirm = |cx: &mut gpui::VisualTestContext| {
            workspace.read_with(cx, |workspace, cx| {
                workspace.explorer.read(cx).delete_confirm()
            })
        };
        let open_delete_confirm = |cx: &mut gpui::VisualTestContext| {
            set_selection(
                &workspace,
                vec![logs.clone(), app_log.clone(), notes.clone()],
                cx,
            );
            right_click(tree_row_point(2), cx);
            let delete = cx.debug_bounds("ctx-trash").expect("完全に削除…");
            cx.simulate_click(delete.center(), gpui::Modifiers::none());
            draw_explorer(cx);
        };

        open_delete_confirm(cx);
        let asked = confirm(cx).expect("確かめるダイアログが出る");
        assert_eq!(
            asked.paths,
            vec![logs.clone(), notes.clone()],
            "フォルダの中身はフォルダごと"
        );
        assert!(asked.any_dir, "フォルダを含む＝中身ごと消えると言う");
        let detail = workspace.read_with(cx, |workspace, _cx| {
            workspace.confirm_detail_text(&asked.paths)
        });
        assert_eq!(detail, "logs\nnotes.txt", "名前の一覧を出す");
        assert!(cx.debug_bounds("explorer-delete-confirm").is_some());
        // Esc で閉じる（消えない）。
        cx.simulate_keystrokes("escape");
        draw_explorer(cx);
        assert!(confirm(cx).is_none(), "Esc で閉じる");
        assert!(app_log.is_file() && notes.is_file(), "Esc では消えない");
        // キャンセルを押す（消えない）。
        open_delete_confirm(cx);
        let cancel = cx
            .debug_bounds("explorer-delete-cancel")
            .expect("キャンセル");
        cx.simulate_click(cancel.center(), gpui::Modifiers::none());
        draw_explorer(cx);
        assert!(confirm(cx).is_none());
        assert!(
            app_log.is_file() && notes.is_file(),
            "キャンセルでは消えない"
        );

        // 多い時は先頭の数件と「ほか m 件」。
        let many: Vec<PathBuf> = (0..8)
            .map(|index| remote_root.join(format!("{index}.txt")))
            .collect();
        let detail = workspace.read_with(cx, |workspace, _cx| workspace.confirm_detail_text(&many));
        let lines: Vec<&str> = detail.lines().collect();
        assert_eq!(lines.len(), explorer::CONFIRM_LIST_LIMIT + 1);
        assert_eq!(
            lines.last().copied(),
            Some(i18n::t!("explorer.confirm_more", "n" => 3).as_str())
        );

        // ダウンロード（2 項目）= 保存先のフォルダを選ぶ → その中へ同じ名前で。
        set_selection(&workspace, vec![logs.clone(), notes.clone()], cx);
        right_click(tree_row_point(2), cx);
        let download = cx.debug_bounds("ctx-download").expect("ダウンロード…");
        cx.simulate_click(download.center(), gpui::Modifiers::none());
        draw_explorer(cx);
        let chosen = local.clone();
        cx.simulate_path_prompt_response(move |options| {
            assert!(
                options.directories && !options.files,
                "フォルダを選ぶダイアログ"
            );
            Some(vec![chosen])
        });
        draw_explorer(cx);
        assert_eq!(
            std::fs::read_to_string(local.join("logs/app.log"))
                .ok()
                .as_deref(),
            Some("log")
        );
        assert_eq!(
            std::fs::read_to_string(local.join("notes.txt"))
                .ok()
                .as_deref(),
            Some("notes")
        );
        let opens = workspace.read_with(cx, |workspace, _cx| {
            workspace
                .notifications
                .toasts
                .last()
                .and_then(|toast| match &toast.action {
                    Some(crate::workspace::notifications::ToastAction::OpenFolder { folder }) => {
                        Some(folder.clone())
                    }
                    _ => None,
                })
        });
        assert_eq!(
            opens.as_ref(),
            Some(&local),
            "知らせを押すと保存先のフォルダそのものを開く（1 つ上で選ぶのではない）"
        );

        // もう一度: 同じ名前がある → 1 本も保存しない（中身を変えた notes も上書きしない）。
        std::fs::write(&notes, "changed").expect("notes を変える");
        std::fs::remove_dir_all(local.join("logs")).expect("logs を消す");
        set_selection(&workspace, vec![logs.clone(), notes.clone()], cx);
        right_click(tree_row_point(2), cx);
        let download = cx.debug_bounds("ctx-download").expect("ダウンロード…");
        cx.simulate_click(download.center(), gpui::Modifiers::none());
        draw_explorer(cx);
        let chosen = local.clone();
        cx.simulate_path_prompt_response(move |_options| Some(vec![chosen]));
        draw_explorer(cx);
        assert!(
            !local.join("logs").exists(),
            "同じ名前があれば 1 本も保存しない"
        );
        assert_eq!(
            std::fs::read_to_string(local.join("notes.txt"))
                .ok()
                .as_deref(),
            Some("notes"),
            "上書きしない"
        );
        let failure = workspace.read_with(cx, |workspace, _cx| {
            workspace
                .notifications
                .toasts
                .last()
                .map(|toast| toast.text.to_string())
                .unwrap_or_default()
        });
        assert!(
            failure.contains(&i18n::t!("explorer.download_failed", "error" => "")),
            "断ったことを知らせる: {failure}"
        );

        let _removed = std::fs::remove_dir_all(&base);
    }
}
