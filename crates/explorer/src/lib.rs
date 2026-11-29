//! Workspace-independent Explorer model and interaction Entity.

use gpui::{
    div, Context, EventEmitter, FocusHandle, IntoElement, Pixels, Point, Render, SharedString,
    Window,
};
use project::file_operations::FileOperationHistory;
use project::{DirListings, Worktree};
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

#[derive(Clone)]
pub struct TreeRow {
    pub path: PathBuf,
    pub name: SharedString,
    pub is_dir: bool,
    pub depth: usize,
    pub is_expanded: bool,
    pub ignored: bool,
}

#[derive(Clone)]
pub struct ContextMenu {
    pub path: PathBuf,
    pub is_dir: bool,
    /// 行の外（余白）を押した。`path` はそのビューの文脈フォルダ（ツリー = ルート / カラム =
    /// その段 / アイコン = 現在フォルダ・D&D の余白と同じ）で、メニューにはフォルダの中への操作
    /// （新規作成・Finder で表示 等）だけを出す。名前の変更・ゴミ箱のような項目そのものへの操作は
    /// 出さない（ツリーの余白から根のフォルダを消させない）。
    pub background: bool,
    pub position: Point<Pixels>,
    /// 「選んでいる全部」に効く項目（複製・ゴミ箱・完全に削除・ダウンロード・ステージ・破棄）の対象。
    /// 選んでいる行を右クリックした時は選んでいる全部（行の並び）、それ以外は `path` だけ。
    /// 余白のメニューでは空。
    pub targets: Vec<PathBuf>,
}

/// 「変更を破棄」の確認（取り消せない操作なので、押した後に一度聞く・D16）。複数を選んでいれば
/// 破棄できる全部を 1 回で聞く。
#[derive(Clone)]
pub struct DiscardConfirm {
    /// 破棄するファイルと、押した時点の git 状態。未追跡・add しただけ（git で戻す先が無い）は
    /// ゴミ箱へ入れる、と本文で言い分ける。
    pub items: Vec<(PathBuf, project::StatusKind)>,
}

/// 接続先の「完全に削除…」の確認。接続先はゴミ箱を使わない（取り消せない）ので、名前を出して聞く。
#[derive(Clone)]
pub struct DeleteConfirm {
    /// 消すもの（フォルダの中にあるものを一緒に選んでいても、フォルダだけ・[`top_level_paths`]）。
    pub paths: Vec<PathBuf>,
    /// どれかがフォルダなら「中身ごと消える」と本文で言う。
    pub any_dir: bool,
    /// 聞いた時の project。確かめる前に別の project へ移っていたら消さない。
    pub project_index: usize,
}

/// ツリーの選択（複数・2026-11-29）。普通のクリック = 1 件に戻す・⌘（Windows は Ctrl）+クリック =
/// 足す / 外す・Shift+クリック = 起点からその行まで（見えている行の並び）。
///
/// `paths` は選んだ順で、最後が「いま触った」項目（[`Self::primary`]）。1 件しか扱わない操作
/// （アイコン表示の選択・アップロード先・⌥⌘C の 1 件）はそれを使う。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Selection {
    paths: Vec<PathBuf>,
    /// Shift+クリックの起点。Shift+クリックでは動かない（続けて押すと同じ起点から選び直す）。
    anchor: Option<PathBuf>,
}

impl Selection {
    /// いま触った項目（選んでいなければ `None`）。
    pub fn primary(&self) -> Option<&PathBuf> {
        self.paths.last()
    }

    pub fn paths(&self) -> &[PathBuf] {
        &self.paths
    }

    pub fn len(&self) -> usize {
        self.paths.len()
    }

    pub fn is_empty(&self) -> bool {
        self.paths.is_empty()
    }

    pub fn contains(&self, path: &Path) -> bool {
        self.paths.iter().any(|selected| selected == path)
    }

    pub fn anchor(&self) -> Option<&PathBuf> {
        self.anchor.as_ref()
    }

    /// `path` だけを選ぶ（起点もここ）。
    pub fn select_only(&mut self, path: PathBuf) {
        self.anchor = Some(path.clone());
        self.paths = vec![path];
    }

    /// `path` があればそれだけ、無ければ解除。
    pub fn set_single(&mut self, path: Option<PathBuf>) {
        match path {
            Some(path) => self.select_only(path),
            None => self.clear(),
        }
    }

    pub fn clear(&mut self) {
        self.paths.clear();
        self.anchor = None;
    }

    /// `paths` を選ぶ（複製でできたもの等）。起点は最後のもの。
    pub fn select_all(&mut self, paths: Vec<PathBuf>) {
        let mut unique: Vec<PathBuf> = Vec::with_capacity(paths.len());
        for path in paths {
            if !unique.contains(&path) {
                unique.push(path);
            }
        }
        self.anchor = unique.last().cloned();
        self.paths = unique;
    }

    /// ⌘+クリック: 選んでいなければ足し、選んでいれば外す。起点はこの項目へ移す。
    pub fn toggle(&mut self, path: PathBuf) {
        if let Some(index) = self.paths.iter().position(|selected| *selected == path) {
            self.paths.remove(index);
        } else {
            self.paths.push(path.clone());
        }
        self.anchor = Some(path);
    }

    /// Shift+クリック: 起点から `target` までを、見えている行（`rows`）の並びで選ぶ（今の選択は
    /// 置き換える）。起点は動かさない。起点が無い・見えていない時は `target` だけを選んで起点にする。
    pub fn select_range(&mut self, target: PathBuf, rows: &[TreeRow]) {
        let position = |path: &Path| rows.iter().position(|row| row.path == path);
        let anchor_index = self.anchor.as_deref().and_then(position);
        let (Some(anchor_index), Some(target_index)) = (anchor_index, position(&target)) else {
            self.select_only(target);
            return;
        };
        let (start, end) = if anchor_index <= target_index {
            (anchor_index, target_index)
        } else {
            (target_index, anchor_index)
        };
        let mut paths: Vec<PathBuf> = rows[start..=end]
            .iter()
            .map(|row| row.path.clone())
            .filter(|path| *path != target)
            .collect();
        paths.push(target);
        self.paths = paths;
    }

    /// Esc: いま触った 1 件に戻す。
    pub fn collapse_to_primary(&mut self) {
        let primary = self.paths.pop();
        self.set_single(primary);
    }

    /// `keep` が false を返した項目を外す（起点も）。
    pub fn retain(&mut self, mut keep: impl FnMut(&Path) -> bool) {
        self.paths.retain(|path| keep(path));
        if self.anchor.as_deref().is_some_and(|anchor| !keep(anchor)) {
            self.anchor = None;
        }
    }

    /// 選んでいる項目を、見えている行の並びで（行に無いものは選んだ順で後ろへ）。
    pub fn in_row_order(&self, rows: &[TreeRow]) -> Vec<PathBuf> {
        let mut ordered: Vec<PathBuf> = rows
            .iter()
            .filter(|row| self.contains(&row.path))
            .map(|row| row.path.clone())
            .collect();
        for path in &self.paths {
            if !ordered.contains(path) {
                ordered.push(path.clone());
            }
        }
        ordered
    }
}

/// まとめて処理する時の対象: 選んだフォルダの中にあるもの（と重なり）を除く。フォルダごと処理する
/// ので中身を二重に処理しない・先に消えた項目で失敗しない。並びは保つ。
pub fn top_level_paths(paths: &[PathBuf]) -> Vec<PathBuf> {
    let mut result: Vec<PathBuf> = Vec::with_capacity(paths.len());
    for path in paths {
        let inside_another = paths
            .iter()
            .any(|other| other != path && path.starts_with(other));
        if !inside_another && !result.contains(path) {
            result.push(path.clone());
        }
    }
    result
}

/// 確認ダイアログに並べる名前の数。多い時は先頭のこれだけと「ほか m 件」。
pub const CONFIRM_LIST_LIMIT: usize = 5;

/// 確認ダイアログに出す名前の一覧（先頭 [`CONFIRM_LIST_LIMIT`] 件と、残りの件数）。
pub fn confirm_list(names: &[String]) -> (Vec<String>, usize) {
    let shown: Vec<String> = names.iter().take(CONFIRM_LIST_LIMIT).cloned().collect();
    let rest = names.len().saturating_sub(shown.len());
    (shown, rest)
}

#[derive(Clone)]
pub struct Naming {
    pub kind: NamingKind,
    pub parent: PathBuf,
    pub target: Option<PathBuf>,
    pub value: String,
    pub focus: FocusHandle,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum NamingKind {
    NewFile,
    NewDir,
    Rename,
}

impl Naming {
    /// ツリーのどこに入力行を差すか（[`tree_display_rows`] に渡す形）。
    pub fn placement(&self) -> NamingPlacement<'_> {
        NamingPlacement {
            kind: self.kind,
            parent: &self.parent,
            target: self.target.as_deref(),
        }
    }
}

/// インライン命名の入力行の置き場所。新規は親フォルダの直後（親がルートなら先頭）、
/// 名前の変更は対象行の代わりに出る。
#[derive(Clone, Copy, Debug)]
pub struct NamingPlacement<'a> {
    pub kind: NamingKind,
    pub parent: &'a Path,
    pub target: Option<&'a Path>,
}

/// ツリーに実際に並ぶ 1 行（D25: 見えている範囲だけを描くため、並びを先に数える）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TreeDisplayRow {
    /// [`ExplorerProject::rows`] の添字。
    Entry(usize),
    /// インライン命名の入力行。
    Naming { depth: usize },
}

/// ツリーの行の並び（命名の入力行を差し込んだ後）。I/O はしない。
pub fn tree_display_rows(
    rows: &[TreeRow],
    naming: Option<NamingPlacement<'_>>,
    root: &Path,
) -> Vec<TreeDisplayRow> {
    let creating = naming.filter(|naming| naming.kind != NamingKind::Rename);
    let renaming = naming
        .filter(|naming| naming.kind == NamingKind::Rename)
        .and_then(|naming| naming.target);
    // 新規の入力行を差す場所（rows の添字・その前に差す）と深さ。
    let insert = creating.and_then(|naming| creating_row_position(rows, naming, root));
    let mut display = Vec::with_capacity(rows.len() + 1);
    for (index, row) in rows.iter().enumerate() {
        if let Some((at, depth)) = insert {
            if at == index {
                display.push(TreeDisplayRow::Naming { depth });
            }
        }
        if renaming == Some(row.path.as_path()) {
            display.push(TreeDisplayRow::Naming { depth: row.depth });
            continue;
        }
        display.push(TreeDisplayRow::Entry(index));
    }
    if let Some((at, depth)) = insert {
        if at >= rows.len() {
            display.push(TreeDisplayRow::Naming { depth });
        }
    }
    display
}

/// 新規の入力行を、作るフォルダの中のどこに差すか（rows の添字・その前に差す, 深さ）。
/// フォルダは先・ファイルは後に並ぶので、新規フォルダは中身の先頭、**新規ファイルは中のファイルの
/// 先頭**（フォルダの後ろ）に出す（2026-11-29 本人要望: 先頭に出ると、フォルダが多い時に入力前 → 入力中 →
/// 確定後の視線の移動が大きい）。中にファイルが無ければ、中身（開いているフォルダの子孫も含む）の後ろ。
/// 作るフォルダがツリーに無い（閉じた先祖の下）なら `None`。
fn creating_row_position(
    rows: &[TreeRow],
    naming: NamingPlacement<'_>,
    root: &Path,
) -> Option<(usize, usize)> {
    // 作るフォルダの中身が rows のどこからどこまでか（子孫は親より深い）。
    let (start, child_depth) = if naming.parent == root {
        (0, 0)
    } else {
        let parent = rows
            .iter()
            .position(|row| row.is_dir && row.path == naming.parent)?;
        (parent + 1, rows[parent].depth + 1)
    };
    let end = rows[start..]
        .iter()
        .position(|row| row.depth < child_depth)
        .map_or(rows.len(), |offset| start + offset);
    let at = match naming.kind {
        NamingKind::NewFile => naming_insert_index(
            naming.kind,
            rows[start..end]
                .iter()
                .filter(|row| row.depth == child_depth)
                .map(|row| row.is_dir),
        )
        .and_then(|nth_child| {
            rows[start..end]
                .iter()
                .enumerate()
                .filter(|(_, row)| row.depth == child_depth)
                .nth(nth_child)
                .map(|(offset, _)| start + offset)
        })
        .unwrap_or(end),
        _ => start,
    };
    Some((at, child_depth))
}

/// フォルダの直下の並び（フォルダが先・ファイルが後。`true` = フォルダ）の中で、新規の入力を差す
/// 位置（その項目の前に差す）。新規フォルダは先頭、新規ファイルは最初のファイルの前（ファイルが無ければ
/// 末尾 = 並びの数）。カラム・アイコン表示もこれで同じ位置に出す。
pub fn naming_insert_index(kind: NamingKind, is_dir: impl Iterator<Item = bool>) -> Option<usize> {
    match kind {
        NamingKind::NewFile => {
            let mut count = 0;
            for (index, is_dir) in is_dir.enumerate() {
                if !is_dir {
                    return Some(index);
                }
                count = index + 1;
            }
            Some(count)
        }
        NamingKind::NewDir => Some(0),
        NamingKind::Rename => None,
    }
}

/// 横スクロールの幅を測らせる行（D25）。仮想化すると見えている行しか描かないので、
/// 「インデント + 名前の長さ」が最大の行を 1 つ選んで測らせる（インデント 1 段 ≒ 2 文字・
/// ASCII 以外は 2 文字分に数える）。行が無ければ `None`。
pub fn widest_display_row(rows: &[TreeRow], display: &[TreeDisplayRow]) -> Option<usize> {
    display
        .iter()
        .enumerate()
        .max_by_key(|(_, row)| match row {
            TreeDisplayRow::Entry(index) => rows.get(*index).map_or(0, |row| {
                row.depth * 2
                    + row
                        .name
                        .chars()
                        .map(|character| if character.is_ascii() { 1 } else { 2 })
                        .sum::<usize>()
            }),
            TreeDisplayRow::Naming { depth } => depth * 2 + 24,
        })
        .map(|(index, _)| index)
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ViewMode {
    Tree,
    Columns,
    Icons,
}

/// Project ごとの tree/navigation state。FS 読み込みは `refresh`（同期）か、
/// `directories_to_read` → 背景で [`project::read_listings_on`] → `apply_listings`（非同期）
/// の形でだけ行う。行の組み立て自体は I/O をしない。
pub struct ExplorerProject {
    pub expanded: HashSet<PathBuf>,
    pub rows: Vec<TreeRow>,
    /// ツリーの選択（複数・[`Selection`]）。
    pub selection: Selection,
    pub current_dir: Option<PathBuf>,
    /// このプロジェクトでのファイル操作の取り消し履歴（⌘Z・H30）。メモリだけに持つ。
    pub history: FileOperationHistory,
    /// 最近開いたファイル（新しい順・⌘P の並びに使う・D19）。メモリだけに持つ。起動時や
    /// プロジェクト切替で開き直したタブは「まだ無ければ一番古い位置に」積む（本物の新しい順を崩さない）。
    recent: Vec<PathBuf>,
    dir_listings: RefCell<DirListings>,
    /// 背景再構築の世代。古い読み取り結果が新しい状態を上書きしないための番号。
    refresh_generation: u64,
}

impl Default for ExplorerProject {
    fn default() -> Self {
        Self {
            expanded: HashSet::new(),
            rows: Vec::new(),
            selection: Selection::default(),
            current_dir: None,
            history: FileOperationHistory::default(),
            recent: Vec::new(),
            dir_listings: RefCell::new(HashMap::new()),
            refresh_generation: 0,
        }
    }
}

impl ExplorerProject {
    /// 同期版: 読み取りと反映を一度に行う。local 用（一瞬で終わる）。remote はディレクトリ
    /// 1 つにつき SSH の往復になるので、controller が読み取りだけ背景へ出す。
    pub fn refresh(&mut self, worktree: &Worktree) {
        let root = worktree.root().to_path_buf();
        let mut listings = DirListings::new();
        for directory in self.directories_to_read(&root) {
            listings.insert(
                directory.clone(),
                worktree.read_any_dir(&directory).unwrap_or_default(),
            );
        }
        self.apply_listings(&root, listings);
    }

    /// 表示に必要なディレクトリ（root・展開中・カラム連鎖の祖先）。I/O はしない。
    pub fn directories_to_read(&self, root: &Path) -> Vec<PathBuf> {
        let mut directories = self.expanded.iter().cloned().collect::<Vec<_>>();
        directories.push(root.to_path_buf());
        if let Some(current) = &self.current_dir {
            // Finder 風カラム表示は root → current の各ディレクトリを 1 カラムずつ描く。
            // current だけを cache すると、深さ 2 以上では中間カラムが cache miss になり、
            // 選択中の階層だけが透明になったように見える。Render 中に I/O はしない契約を
            // 保ったまま、表示に必要な祖先を refresh 時にまとめて読み込む。
            let mut directory = current.as_path();
            loop {
                directories.push(directory.to_path_buf());
                if directory == root {
                    break;
                }
                let Some(parent) = directory.parent() else {
                    break;
                };
                if parent.starts_with(root) || parent == root {
                    directory = parent;
                } else {
                    // root 外ブラウズはカラム連鎖を作らないため current だけでよい。
                    break;
                }
            }
        }
        directories.sort();
        directories.dedup();
        directories
    }

    /// 読み取り結果を反映して行を組み直す。I/O はしない。
    /// 読み直して消えた項目は選択から外す（親のフォルダを読んだのに無かったもの。親をまだ読んで
    /// いない項目は分からないので残す）。
    pub fn apply_listings(&mut self, root: &Path, listings: DirListings) {
        self.selection.retain(
            |path| match path.parent().and_then(|parent| listings.get(parent)) {
                Some(entries) => entries.iter().any(|entry| entry.path == path),
                None => true,
            },
        );
        *self.dir_listings.borrow_mut() = listings;
        self.rebuild_rows(root);
    }

    /// 手元のキャッシュだけで行を組み直す（展開/折り畳みの即時反映用）。
    /// まだ読んでいないディレクトリは、読み取りが届くまで空のまま。
    pub fn rebuild_rows(&mut self, root: &Path) {
        let mut rows = Vec::new();
        {
            let listings = self.dir_listings.borrow();
            build_rows(&listings, root, 0, &self.expanded, &mut rows);
        }
        self.rows = rows;
    }

    /// 背景再構築を 1 回始める。返った世代を [`Self::is_latest_refresh`] で照合してから反映する
    /// （最後に始めたものだけを採用する。並び順が入れ替わって古い展開状態が勝つのを防ぐ）。
    pub fn begin_refresh(&mut self) -> u64 {
        self.refresh_generation += 1;
        self.refresh_generation
    }

    pub fn is_latest_refresh(&self, generation: u64) -> bool {
        self.refresh_generation == generation
    }

    /// 覚えておく「最近開いたファイル」の数。
    pub const RECENT_LIMIT: usize = 20;

    /// ファイルを開いた（タブを選んだ）ことを覚える。同じファイルは先頭へ寄せ直す。
    pub fn note_opened(&mut self, path: &Path) {
        self.recent.retain(|recent| recent != path);
        self.recent.insert(0, path.to_path_buf());
        self.recent.truncate(Self::RECENT_LIMIT);
    }

    /// 開き直したタブ（起動時の復元・プロジェクト切替）を覚える。まだ無ければ一番古い位置に
    /// 足すだけで、既にある順は動かさない。
    pub fn note_reopened(&mut self, path: &Path) {
        if self.recent.len() < Self::RECENT_LIMIT
            && !self.recent.iter().any(|recent| recent == path)
        {
            self.recent.push(path.to_path_buf());
        }
    }

    /// 最近開いたファイル（新しい順）。
    pub fn recent_files(&self) -> &[PathBuf] {
        &self.recent
    }

    /// Render-safe cache lookup. Missing directories are empty until the controller refreshes.
    pub fn listed_dir(&self, dir: &Path) -> Vec<project::Entry> {
        self.dir_listings
            .borrow()
            .get(dir)
            .cloned()
            .unwrap_or_default()
    }
}

fn build_rows(
    listings: &DirListings,
    dir: &Path,
    depth: usize,
    expanded: &HashSet<PathBuf>,
    rows: &mut Vec<TreeRow>,
) {
    let Some(entries) = listings.get(dir) else {
        return;
    };
    for entry in entries {
        let is_expanded = entry.is_dir && expanded.contains(&entry.path);
        rows.push(TreeRow {
            path: entry.path.clone(),
            name: entry.name.clone().into(),
            is_dir: entry.is_dir,
            depth,
            is_expanded,
            ignored: entry.ignored,
        });
        if is_expanded {
            build_rows(listings, &entry.path, depth + 1, expanded, rows);
        }
    }
}

pub enum ExplorerEvent {
    OpenPath(PathBuf),
    FilesChanged,
    Focus,
}

/// Explorer interaction state. Rendering can be migrated independently without changing ownership.
pub struct Explorer {
    view: ViewMode,
    context_menu: Option<ContextMenu>,
    naming: Option<Naming>,
    discard_confirm: Option<DiscardConfirm>,
    delete_confirm: Option<DeleteConfirm>,
}

impl Explorer {
    pub fn new(view: ViewMode) -> Self {
        Self {
            view,
            context_menu: None,
            naming: None,
            discard_confirm: None,
            delete_confirm: None,
        }
    }

    pub fn discard_confirm(&self) -> Option<DiscardConfirm> {
        self.discard_confirm.clone()
    }

    pub fn set_discard_confirm(&mut self, confirm: Option<DiscardConfirm>, cx: &mut Context<Self>) {
        self.discard_confirm = confirm;
        cx.notify();
    }

    pub fn delete_confirm(&self) -> Option<DeleteConfirm> {
        self.delete_confirm.clone()
    }

    pub fn set_delete_confirm(&mut self, confirm: Option<DeleteConfirm>, cx: &mut Context<Self>) {
        self.delete_confirm = confirm;
        cx.notify();
    }

    pub fn view(&self) -> ViewMode {
        self.view
    }

    pub fn set_view(&mut self, view: ViewMode, cx: &mut Context<Self>) {
        self.view = view;
        cx.notify();
    }

    pub fn context_menu(&self) -> Option<ContextMenu> {
        self.context_menu.clone()
    }

    pub fn show_context_menu(&mut self, menu: ContextMenu, cx: &mut Context<Self>) {
        self.context_menu = Some(menu);
        cx.notify();
    }

    pub fn hide_context_menu(&mut self, cx: &mut Context<Self>) {
        self.context_menu = None;
        cx.notify();
    }

    pub fn naming(&self) -> Option<Naming> {
        self.naming.clone()
    }

    pub fn set_naming(&mut self, naming: Naming, cx: &mut Context<Self>) {
        self.naming = Some(naming);
        cx.notify();
    }

    pub fn take_naming(&mut self, cx: &mut Context<Self>) -> Option<Naming> {
        let naming = self.naming.take();
        cx.notify();
        naming
    }

    pub fn update_naming(&mut self, update: impl FnOnce(&mut Naming), cx: &mut Context<Self>) {
        if let Some(naming) = &mut self.naming {
            update(naming);
            cx.notify();
        }
    }
}

impl EventEmitter<ExplorerEvent> for Explorer {}

impl Render for Explorer {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_directory_cache_is_render_safe() {
        let project = ExplorerProject::default();
        assert!(project.listed_dir(Path::new("/missing")).is_empty());
    }

    fn row(path: &str, depth: usize, is_dir: bool) -> TreeRow {
        TreeRow {
            path: PathBuf::from(path),
            name: SharedString::from(
                Path::new(path)
                    .file_name()
                    .map(|name| name.to_string_lossy().to_string())
                    .unwrap_or_default(),
            ),
            is_dir,
            depth,
            is_expanded: is_dir,
            ignored: false,
        }
    }

    #[test]
    fn recent_files_keep_the_newest_first_without_duplicates() {
        let mut project = ExplorerProject::default();
        for name in ["a.rs", "b.rs", "a.rs"] {
            project.note_opened(Path::new(name));
        }
        assert_eq!(
            project.recent_files(),
            &[PathBuf::from("a.rs"), PathBuf::from("b.rs")]
        );
        for index in 0..ExplorerProject::RECENT_LIMIT + 3 {
            project.note_opened(&PathBuf::from(format!("{index}.rs")));
        }
        assert_eq!(project.recent_files().len(), ExplorerProject::RECENT_LIMIT);

        // 開き直したタブは順を崩さず、無ければ一番古い位置へ。
        let mut project = ExplorerProject::default();
        project.note_opened(Path::new("new.rs"));
        project.note_reopened(Path::new("restored.rs"));
        project.note_reopened(Path::new("new.rs"));
        assert_eq!(
            project.recent_files(),
            &[PathBuf::from("new.rs"), PathBuf::from("restored.rs")]
        );
    }

    #[test]
    fn display_rows_splice_the_naming_row() {
        let root = Path::new("/p");
        let rows = vec![
            row("/p/src", 0, true),
            row("/p/src/main.rs", 1, false),
            row("/p/README.md", 0, false),
        ];
        assert_eq!(
            tree_display_rows(&rows, None, root),
            vec![
                TreeDisplayRow::Entry(0),
                TreeDisplayRow::Entry(1),
                TreeDisplayRow::Entry(2)
            ]
        );
        // 新規（親 = src）: src 行の直後に 1 段深い入力行。
        let new_in_src = NamingPlacement {
            kind: NamingKind::NewFile,
            parent: Path::new("/p/src"),
            target: None,
        };
        assert_eq!(
            tree_display_rows(&rows, Some(new_in_src), root),
            vec![
                TreeDisplayRow::Entry(0),
                TreeDisplayRow::Naming { depth: 1 },
                TreeDisplayRow::Entry(1),
                TreeDisplayRow::Entry(2)
            ]
        );
        // 新規（親 = ルート）: 先頭。
        let new_at_root = NamingPlacement {
            kind: NamingKind::NewDir,
            parent: root,
            target: None,
        };
        assert_eq!(
            tree_display_rows(&rows, Some(new_at_root), root).first(),
            Some(&TreeDisplayRow::Naming { depth: 0 })
        );
        // 名前の変更: 対象行の代わり（行数は変わらない）。
        let rename = NamingPlacement {
            kind: NamingKind::Rename,
            parent: Path::new("/p/src"),
            target: Some(Path::new("/p/src/main.rs")),
        };
        assert_eq!(
            tree_display_rows(&rows, Some(rename), root),
            vec![
                TreeDisplayRow::Entry(0),
                TreeDisplayRow::Naming { depth: 1 },
                TreeDisplayRow::Entry(2)
            ]
        );
    }

    /// 新規ファイルの入力行は、作るフォルダの中の**ファイルの先頭**（フォルダの後ろ）に出る
    /// （2026-11-29 本人要望）。開いているフォルダの中身も飛ばす。新規フォルダは中身の先頭のまま。
    #[test]
    fn a_new_file_row_goes_before_the_first_file_after_the_folders() {
        let root = Path::new("/p");
        let rows = vec![
            row("/p/assets", 0, true),
            row("/p/crates", 0, true),
            row("/p/crates/a", 1, true),
            row("/p/crates/a/lib.rs", 2, false),
            row("/p/docs", 0, true),
            row("/p/Cargo.toml", 0, false),
            row("/p/README.md", 0, false),
        ];
        let at_root = |kind| NamingPlacement {
            kind,
            parent: root,
            target: None,
        };
        // ルートに新規ファイル: docs（最後のフォルダ）の後・Cargo.toml の前。
        let display = tree_display_rows(&rows, Some(at_root(NamingKind::NewFile)), root);
        let naming = display
            .iter()
            .position(|row| matches!(row, TreeDisplayRow::Naming { .. }))
            .expect("入力行がある");
        assert_eq!(display[naming], TreeDisplayRow::Naming { depth: 0 });
        assert_eq!(display[naming - 1], TreeDisplayRow::Entry(4), "フォルダの後ろ");
        assert_eq!(display[naming + 1], TreeDisplayRow::Entry(5), "ファイルの先頭");
        // ルートに新規フォルダ: 先頭のまま。
        assert_eq!(
            tree_display_rows(&rows, Some(at_root(NamingKind::NewDir)), root).first(),
            Some(&TreeDisplayRow::Naming { depth: 0 })
        );
        // フォルダしか無いフォルダ（crates）に新規ファイル: 開いている a の中身（lib.rs）の後ろ。
        let in_crates = NamingPlacement {
            kind: NamingKind::NewFile,
            parent: Path::new("/p/crates"),
            target: None,
        };
        let display = tree_display_rows(&rows, Some(in_crates), root);
        let naming = display
            .iter()
            .position(|row| matches!(row, TreeDisplayRow::Naming { .. }))
            .expect("入力行がある");
        assert_eq!(display[naming], TreeDisplayRow::Naming { depth: 1 });
        assert_eq!(display[naming - 1], TreeDisplayRow::Entry(3), "a の中身の後ろ");
        assert_eq!(display[naming + 1], TreeDisplayRow::Entry(4), "次の docs の前");
        // ファイルしか無い空でないフォルダも、フォルダだけのフォルダも、空のフォルダも数え方は同じ。
        let only_files = [false, false];
        let only_dirs = [true, true];
        assert_eq!(
            naming_insert_index(NamingKind::NewFile, only_files.into_iter()),
            Some(0)
        );
        assert_eq!(
            naming_insert_index(NamingKind::NewFile, only_dirs.into_iter()),
            Some(2)
        );
        assert_eq!(
            naming_insert_index(NamingKind::NewFile, std::iter::empty()),
            Some(0)
        );
        assert_eq!(
            naming_insert_index(NamingKind::NewDir, only_files.into_iter()),
            Some(0)
        );
        assert_eq!(
            naming_insert_index(NamingKind::Rename, only_files.into_iter()),
            None
        );
    }

    fn paths(selection: &Selection) -> Vec<&str> {
        selection
            .paths()
            .iter()
            .map(|path| path.to_str().unwrap_or_default())
            .collect()
    }

    /// ⌘+クリック = 足す / 外す（起点はそこへ）・Shift+クリック = 起点から見えている行の並びで範囲
    /// （起点は動かない・続けて押すと選び直す）・Esc = いま触った 1 件へ。
    #[test]
    fn selection_toggles_ranges_and_collapses() {
        let rows = vec![
            row("/p/a", 0, false),
            row("/p/b", 0, true),
            row("/p/b/c", 1, false),
            row("/p/d", 0, false),
            row("/p/e", 0, false),
        ];
        let mut selection = Selection::default();
        selection.select_only(PathBuf::from("/p/b"));
        selection.select_range(PathBuf::from("/p/d"), &rows);
        assert_eq!(paths(&selection), vec!["/p/b", "/p/b/c", "/p/d"]);
        assert_eq!(
            selection.anchor(),
            Some(&PathBuf::from("/p/b")),
            "起点は動かない"
        );
        // 同じ起点から上へ選び直す（前の範囲は置き換わる）。
        selection.select_range(PathBuf::from("/p/a"), &rows);
        assert_eq!(paths(&selection), vec!["/p/b", "/p/a"]);
        assert_eq!(selection.primary(), Some(&PathBuf::from("/p/a")));
        assert_eq!(
            selection.in_row_order(&rows),
            vec![PathBuf::from("/p/a"), PathBuf::from("/p/b")]
        );

        // ⌘+クリックで足す → 外す。起点は押した項目へ移る。
        selection.toggle(PathBuf::from("/p/e"));
        assert!(selection.contains(Path::new("/p/e")));
        assert_eq!(selection.anchor(), Some(&PathBuf::from("/p/e")));
        selection.toggle(PathBuf::from("/p/a"));
        assert_eq!(paths(&selection), vec!["/p/b", "/p/e"]);
        assert_eq!(selection.anchor(), Some(&PathBuf::from("/p/a")));

        // 起点が見えていない（閉じたフォルダの中）→ 押した行だけ・起点もそこへ。
        let collapsed = vec![
            row("/p/a", 0, false),
            row("/p/b", 0, true),
            row("/p/d", 0, false),
        ];
        selection.select_only(PathBuf::from("/p/b/c"));
        selection.select_range(PathBuf::from("/p/d"), &collapsed);
        assert_eq!(paths(&selection), vec!["/p/d"]);
        assert_eq!(selection.anchor(), Some(&PathBuf::from("/p/d")));

        // 閉じたフォルダの中は範囲に入らない。
        selection.select_only(PathBuf::from("/p/a"));
        selection.select_range(PathBuf::from("/p/d"), &collapsed);
        assert_eq!(paths(&selection), vec!["/p/a", "/p/b", "/p/d"]);

        selection.collapse_to_primary();
        assert_eq!(paths(&selection), vec!["/p/d"]);
        selection.clear();
        assert!(selection.is_empty() && selection.anchor().is_none());
    }

    /// 読み直して消えた項目だけが選択から外れる（親を読んでいない項目は残す）。
    #[test]
    fn listings_drop_vanished_items_from_the_selection() {
        let root = Path::new("/p");
        let mut project = ExplorerProject::default();
        project.selection.select_all(vec![
            PathBuf::from("/p/kept.txt"),
            PathBuf::from("/p/gone.txt"),
            PathBuf::from("/p/unread/inner.txt"),
        ]);
        let entry = |path: &str| project::Entry {
            path: PathBuf::from(path),
            name: Path::new(path)
                .file_name()
                .map(|name| name.to_string_lossy().to_string())
                .unwrap_or_default(),
            is_dir: false,
            ignored: false,
        };
        let mut listings = DirListings::new();
        listings.insert(root.to_path_buf(), vec![entry("/p/kept.txt")]);
        project.apply_listings(root, listings);
        assert_eq!(
            project.selection.paths(),
            &[
                PathBuf::from("/p/kept.txt"),
                PathBuf::from("/p/unread/inner.txt")
            ]
        );
    }

    #[test]
    fn nested_selections_are_handled_once_and_long_lists_are_cut() {
        let selected = vec![
            PathBuf::from("/p/src/main.rs"),
            PathBuf::from("/p/src"),
            PathBuf::from("/p/README.md"),
            PathBuf::from("/p/src/deep/x.rs"),
            PathBuf::from("/p/srcs.txt"),
        ];
        assert_eq!(
            top_level_paths(&selected),
            vec![
                PathBuf::from("/p/src"),
                PathBuf::from("/p/README.md"),
                PathBuf::from("/p/srcs.txt"),
            ],
            "フォルダの中のものは除く（名前が前方一致するだけのものは別）"
        );
        let names: Vec<String> = (0..8).map(|index| format!("{index}.txt")).collect();
        let (shown, rest) = confirm_list(&names);
        assert_eq!(shown.len(), CONFIRM_LIST_LIMIT);
        assert_eq!(rest, 3);
        assert_eq!(confirm_list(&names[..2]), (names[..2].to_vec(), 0));
    }

    #[test]
    fn widest_row_counts_indent_and_wide_characters() {
        let rows = vec![
            row("/p/a_long_file_name.rs", 0, false),
            row("/p/d/e/f/deep.rs", 3, false),
            row("/p/日本語のファイル名.md", 0, false),
        ];
        let display = tree_display_rows(&rows, None, Path::new("/p"));
        // 19 文字 / 3 段 + 7 文字 = 13 / 全角 9 文字 + 3 = 21 → 日本語の行が最も広い。
        assert_eq!(widest_display_row(&rows, &display), Some(2));
        assert_eq!(widest_display_row(&[], &[]), None);
    }

    #[test]
    fn refresh_caches_every_directory_in_column_chain() {
        let root = std::env::temp_dir().join(format!(
            "necoder_explorer_columns_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("現在時刻")
                .as_nanos()
        ));
        let created_current = root.join("first/second/current");
        std::fs::create_dir_all(&created_current).expect("深いディレクトリを作成");
        std::fs::write(created_current.join("leaf.txt"), "test").expect("末端ファイルを作成");
        let worktree = Worktree::new(&root).expect("worktree を作成");
        // Worktree は /var → /private/var のような実パスへ正規化するため、UI が保持するのと同じ
        // root 基準のパスで current を組み立てる。
        let first = worktree.root().join("first");
        let second = first.join("second");
        let current = second.join("current");
        let mut project = ExplorerProject {
            current_dir: Some(current.clone()),
            ..ExplorerProject::default()
        };
        project.refresh(&worktree);

        assert_eq!(
            project
                .listed_dir(&first)
                .iter()
                .map(|entry| entry.name.as_str())
                .collect::<Vec<_>>(),
            vec!["second"]
        );
        assert_eq!(
            project
                .listed_dir(&second)
                .iter()
                .map(|entry| entry.name.as_str())
                .collect::<Vec<_>>(),
            vec!["current"]
        );
        assert_eq!(
            project
                .listed_dir(&current)
                .iter()
                .map(|entry| entry.name.as_str())
                .collect::<Vec<_>>(),
            vec!["leaf.txt"]
        );

        std::fs::remove_dir_all(root).expect("テストディレクトリを削除");
    }
}
