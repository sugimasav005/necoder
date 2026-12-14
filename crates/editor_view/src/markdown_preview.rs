//! markdown_preview — `.md` の整形プレビュー（source ⇄ rendered トグルの rendered 側・⌘⇧V）。
//!
//! パースは共有 [`markdown`] crate（[model] 層・GPUI 非依存）、描画（Block→GPUI）だけをここに置く。
//! `agent_panel` の transcript レンダラ（`render_streaming_markdown`）と**視覚語彙を揃える**が、あちらは
//! 選択リージョン機構（M13）と結合するためコード共有はせず、閲覧特化の軽量版を自作する（見た目トークン
//! だけ踏襲＝自作コードの再利用でライセンス上の含みは無い）。引用装飾は後続。
//!
//! 設計原則: 色は識別に集約する（UI-SPEC）。見出しの階層は**サイズと太さだけ**で示し、色や罫線の装飾は
//! 足さない。色が付くのは syn-* トークン（コードブロック）・インラインコード/リンクのみ。

use gpui::{
    canvas, div, fill, img, point, prelude::*, px, relative, size, AnyElement, App, Bounds,
    CursorStyle, DispatchPhase, Element, ElementId, FontStyle, FontWeight, GlobalElementId,
    HighlightStyle, HitboxBehavior, ImageSource, InspectorElementId, InteractiveText, LayoutId,
    MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, ObjectFit, Pixels, Point,
    ScrollHandle, SharedString, StrikethroughStyle, StyledText, TextLayout, UnderlineStyle, Window,
};
use std::cell::{Cell, RefCell};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use theme_core::Theme;

use crate::mermaid_diagram::{is_mermaid, Diagram, MermaidDiagrams};

/// リンクが押された時の受け口（行き先は Markdown に書かれたまま）。解釈（URL・ファイル）は
/// エディタの親が決める — このクレートは Web タブもファイルを開くことも知らない。
pub(crate) type LinkHandler = Rc<dyn Fn(String, &mut Window, &mut App)>;

/// コードブロックのコピーボタンが押された時の受け口（ブロックの通し番号, 中身）。クリップボードへの
/// 書き込みと「コピーしました」を消すタイマーは状態を持つ親（EditorView）が受け持つ。
pub(crate) type CodeCopyHandler = Rc<dyn Fn(usize, String, &mut Window, &mut App)>;

/// mermaid の図の拡大ボタンが押された時の受け口（図のソース）。ダイアログの状態は親（EditorView）が持つ。
pub(crate) type MermaidZoomHandler = Rc<dyn Fn(String, &mut Window, &mut App)>;

/// プレビューの選択の 1 点（`region` = 選べる文字列の文書順の通し番号, `offset` = その文字列の byte）。
/// タプル順で比べる = 文書の上から下の順（プレビューは全ブロックを描くので登録順 = 文書順）。
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub(crate) struct PreviewPoint {
    pub(crate) region: usize,
    pub(crate) offset: usize,
}

/// 選べる文字列の種類。コピーで前の文字列との間に何を挟むか（[`region_separator`]）に使う。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum RegionKind {
    /// 見出し・段落・コードブロック（前とは空行で区切る）。
    Block,
    /// 箇条書きの 1 項目（項目どうしは改行 1 つ）。
    ListItem,
    /// 表の 1 セル（行の中はタブ・行の頭は改行）。
    Cell { row_start: bool },
}

/// `kind` の文字列を、直前の文字列（`previous`）の後ろへ繋ぐときに挟む区切り。
pub(crate) fn region_separator(previous: Option<RegionKind>, kind: RegionKind) -> &'static str {
    match (previous, kind) {
        (None, _) => "",
        (Some(RegionKind::Cell { .. }), RegionKind::Cell { row_start: false }) => "\t",
        (Some(RegionKind::Cell { .. }), RegionKind::Cell { row_start: true }) => "\n",
        (Some(RegionKind::ListItem), RegionKind::ListItem) => "\n",
        _ => "\n\n",
    }
}

/// 1 フレームで描いた選べる文字列（描画のたびに作り直す）。コピーは `text` から切る。
pub(crate) struct PreviewRegion {
    pub(crate) text: SharedString,
    /// 直前の文字列との区切り（[`region_separator`]）。
    pub(crate) separator: &'static str,
    /// ヒットテストに使う（prepaint 後に中身が入る）。
    layout: TextLayout,
    /// 実際に描かれた矩形（paint で記録）。`None` = まだ描かれていない（＝ layout を読むと panic）。
    bounds: Rc<Cell<Option<Bounds<Pixels>>>>,
}

/// プレビューの選択と、コードブロックの「コピーしました」の状態（EditorView が持つ）。
#[derive(Default)]
pub(crate) struct PreviewSelection {
    /// 直近の描画で積んだ選べる文字列（文書順）。
    pub(crate) regions: Vec<PreviewRegion>,
    /// 押した点（anchor）と今の点（head）。
    pub(crate) range: Option<(PreviewPoint, PreviewPoint)>,
    /// ドラッグ中か（mouse down で立ち、mouse up で下ろす）。
    pub(crate) selecting: bool,
    /// 「コピーしました」を出しているコードブロックの通し番号。
    pub(crate) copied_code: Option<usize>,
}

impl PreviewSelection {
    /// 前から後ろの順に並べた選択（空なら None）。
    pub(crate) fn normalized(&self) -> Option<(PreviewPoint, PreviewPoint)> {
        let (anchor, head) = self.range?;
        let (start, end) = if anchor <= head {
            (anchor, head)
        } else {
            (head, anchor)
        };
        (start != end).then_some((start, end))
    }

    /// 選択中の文字列（空選択は None）。
    pub(crate) fn selected_text(&self) -> Option<String> {
        let (start, end) = self.normalized()?;
        selected_text(
            self.regions
                .iter()
                .map(|region| (region.text.as_ref(), region.separator)),
            start,
            end,
        )
    }

    /// 全部を選ぶ（⌘A）。選べる文字列が無ければ false。
    pub(crate) fn select_all(&mut self) -> bool {
        let Some(last) = self.regions.len().checked_sub(1) else {
            return false;
        };
        self.range = Some((
            PreviewPoint {
                region: 0,
                offset: 0,
            },
            PreviewPoint {
                region: last,
                offset: self.regions[last].text.len(),
            },
        ));
        self.selecting = false;
        true
    }

    /// 選択を解く（変わったら true）。
    pub(crate) fn clear(&mut self) -> bool {
        self.selecting = false;
        self.range.take().is_some()
    }

    /// 試験用: `index` 番目の文字列が描かれた矩形。
    #[cfg(test)]
    pub(crate) fn region_bounds(&self, index: usize) -> Option<Bounds<Pixels>> {
        self.regions.get(index)?.bounds.get()
    }

    /// ポインタの位置 → 選択の点（[`point_at`]）。
    pub(crate) fn point_at(&self, position: Point<Pixels>) -> Option<PreviewPoint> {
        point_at(&self.regions, position)
    }
}

/// 選択範囲 `start..end` の文字列を文書順に繋ぐ。`regions` = (文字列, 直前との区切り) の文書順の列。
/// 区切りは 2 つ目以降に取り出した文字列の前にだけ挟む（範囲の頭の区切りは付けない）。
/// 端の offset は文字列の長さと文字境界へ丸める。何も取り出せなければ None。
pub(crate) fn selected_text<'a>(
    regions: impl IntoIterator<Item = (&'a str, &'a str)>,
    start: PreviewPoint,
    end: PreviewPoint,
) -> Option<String> {
    let mut out = String::new();
    let mut any = false;
    for (index, (text, separator)) in regions.into_iter().enumerate() {
        if index < start.region || index > end.region {
            continue;
        }
        let from = if index == start.region {
            floor_char_boundary(text, start.offset)
        } else {
            0
        };
        let to = if index == end.region {
            floor_char_boundary(text, end.offset)
        } else {
            text.len()
        };
        if from >= to {
            continue;
        }
        if any {
            out.push_str(separator);
        }
        out.push_str(&text[from..to]);
        any = true;
    }
    any.then_some(out)
}

/// `index` 以下で最も近い UTF-8 文字境界（長さを超えれば末尾）。
fn floor_char_boundary(text: &str, index: usize) -> usize {
    let mut index = index.min(text.len());
    while index > 0 && !text.is_char_boundary(index) {
        index -= 1;
    }
    index
}

/// ポインタの位置 → 選択の点。文字列の上ならその文字、文字列の間（ブロックの隙間・箇条書きの
/// 記号の左など）は直後の文字列の頭か直前の文字列の末尾へ寄せる。表のセルのように横に並ぶ文字列は
/// x も見る（左にあればそのセルの頭、右にあれば次のセルへ）。描かれていない文字列は見ない。
fn point_at(regions: &[PreviewRegion], position: Point<Pixels>) -> Option<PreviewPoint> {
    let mut previous_end: Option<PreviewPoint> = None;
    for (index, region) in regions.iter().enumerate() {
        let Some(bounds) = region.bounds.get() else {
            continue;
        };
        let start = PreviewPoint {
            region: index,
            offset: 0,
        };
        if bounds.contains(&position) {
            // bounds がある = paint 済み = TextLayout も prepaint 済み。
            let offset = match region.layout.index_for_position(position) {
                Ok(offset) | Err(offset) => floor_char_boundary(region.text.as_ref(), offset),
            };
            return Some(PreviewPoint {
                region: index,
                offset,
            });
        }
        if position.y < bounds.top() {
            return Some(previous_end.unwrap_or(start));
        }
        if position.y <= bounds.bottom() && position.x < bounds.left() {
            return Some(start);
        }
        previous_end = Some(PreviewPoint {
            region: index,
            offset: region.text.len(),
        });
    }
    previous_end
}

/// 子（選べる文字列）が**実際に描かれた**矩形を記録するだけの通し要素。レイアウトは子のものを
/// そのまま使うので、挟んでも見た目は変わらない（agent_panel の transcript と同じ考え方）。
struct RecordedBounds {
    child: AnyElement,
    bounds: Rc<Cell<Option<Bounds<Pixels>>>>,
}

impl Element for RecordedBounds {
    type RequestLayoutState = ();
    type PrepaintState = ();

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        (self.child.request_layout(window, cx), ())
    }

    fn prepaint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        _bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut App,
    ) -> Self::PrepaintState {
        self.child.prepaint(window, cx);
    }

    fn paint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        _prepaint: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        self.child.paint(window, cx);
        self.bounds.set(Some(bounds));
    }
}

/// 1 回の描画で共有する道具: リンクの受け口と要素 id、選べる文字列の登録先、コードブロックの番号。
struct Build<'a> {
    on_link: LinkHandler,
    next_link_id: Cell<usize>,
    /// 今の選択（前から後ろの順）。選択の背景は描くときに文字列ごとに切って重ねる。
    selection: Option<(PreviewPoint, PreviewPoint)>,
    selection_color: gpui::Hsla,
    regions: RefCell<Vec<PreviewRegion>>,
    previous_kind: Cell<Option<RegionKind>>,
    next_code: Cell<usize>,
    copied_code: Option<usize>,
    on_copy_code: CodeCopyHandler,
    /// コピーボタンの書体（コードブロックの中でも UI の書体で出す）。
    ui_font: SharedString,
    /// mermaid の図（呼び出し側が描画前に [`MermaidDiagrams::sync`] で揃えておく）。
    diagrams: &'a MermaidDiagrams,
    /// 図の拡大ボタン（コピーボタンの右）。
    on_zoom_mermaid: MermaidZoomHandler,
}

impl Build<'_> {
    fn next_link_id(&self) -> usize {
        let id = self.next_link_id.get();
        self.next_link_id.set(id + 1);
        id
    }

    fn next_code(&self) -> usize {
        let index = self.next_code.get();
        self.next_code.set(index + 1);
        index
    }

    /// 次に積む文字列に掛かる選択の byte 範囲。
    fn selection_in(&self, region: usize, len: usize) -> Option<Range<usize>> {
        let (start, end) = self.selection?;
        if region < start.region || region > end.region {
            return None;
        }
        let from = if region == start.region {
            start.offset.min(len)
        } else {
            0
        };
        let to = if region == end.region {
            end.offset.min(len)
        } else {
            len
        };
        (from < to).then_some(from..to)
    }

    /// 装飾済みの文字列を選べる形で描く: 選択の背景を `combine_highlights` で装飾に重ね、
    /// 文字列を登録してヒットテストに使えるようにする。リンクがあれば押せる形にする。
    fn selectable(
        &self,
        text: String,
        highlights: Vec<(Range<usize>, HighlightStyle)>,
        targets: Vec<(Range<usize>, String)>,
        kind: RegionKind,
    ) -> AnyElement {
        let region = self.regions.borrow().len();
        let text = SharedString::from(text);
        let selection = self.selection_in(region, text.len()).map(|range| {
            (
                range,
                HighlightStyle {
                    background_color: Some(self.selection_color),
                    ..Default::default()
                },
            )
        });
        let styled = build_styled_text(text.clone(), highlights, selection);
        let bounds = Rc::new(Cell::new(None));
        self.regions.borrow_mut().push(PreviewRegion {
            text,
            separator: region_separator(self.previous_kind.get(), kind),
            layout: styled.layout().clone(),
            bounds: bounds.clone(),
        });
        self.previous_kind.set(Some(kind));
        let child = if targets.is_empty() {
            styled.into_any_element()
        } else {
            let ranges = targets.iter().map(|(range, _)| range.clone()).collect();
            let destinations: Vec<String> = targets
                .into_iter()
                .map(|(_, destination)| destination)
                .collect();
            let on_click = self.on_link.clone();
            InteractiveText::new(("markdown-link", self.next_link_id()), styled)
                .on_click(ranges, move |index, window, cx| {
                    if let Some(destination) = destinations.get(index) {
                        on_click(destination.clone(), window, cx);
                    }
                })
                .into_any_element()
        };
        RecordedBounds { child, bounds }.into_any_element()
    }
}

/// 見出しレベル→文字サイズ（閲覧用に chat より大きめ・階層は size と weight だけで示す）。
fn heading_size(level: u8) -> f32 {
    match level {
        1 => 24.0,
        2 => 19.0,
        3 => 16.5,
        4 => 15.0,
        _ => 14.0,
    }
}

/// ブロック列を縦スクロールの読み物として組む。`scroll` は呼び出し側（EditorView）が保持する
/// 別系統のスクロール位置（EditorElement の縦スクロールとは独立）。
/// `scrollbar_grab` は右端のスクロールバーを掴んでいる間の状態（[`render_scrollbar`]）。
/// `base_dir` は相対パス画像の解決基準（= `.md` の親ディレクトリ。無題バッファは None）。
/// `selection` の選択を背景で描き、描いた選べる文字列（文書順）を返す（呼び出し側が
/// [`PreviewSelection::regions`] へ入れ、ヒットテストとコピーに使う）。
#[allow(clippy::too_many_arguments)]
pub(crate) fn render_preview(
    blocks: &[markdown::Block],
    front_matter: Option<&markdown::FrontMatter>,
    theme: &Theme,
    font_size: f32,
    code_font: SharedString,
    ui_font: SharedString,
    scroll: &ScrollHandle,
    scrollbar_grab: &Rc<Cell<Option<f32>>>,
    base_dir: Option<&Path>,
    on_link: LinkHandler,
    selection: &PreviewSelection,
    on_copy_code: CodeCopyHandler,
    diagrams: &MermaidDiagrams,
    on_zoom_mermaid: MermaidZoomHandler,
) -> (AnyElement, Vec<PreviewRegion>) {
    let build = Build {
        on_link,
        next_link_id: Cell::new(0),
        selection: selection.normalized(),
        selection_color: theme_core::editor_selection(),
        regions: RefCell::new(Vec::new()),
        previous_kind: Cell::new(None),
        next_code: Cell::new(0),
        copied_code: selection.copied_code,
        on_copy_code,
        ui_font,
        diagrams,
        on_zoom_mermaid,
    };
    let prose = font_size + 1.0; // 本文は code より僅かに大きく（読み物として）
                                 // ブロックはスクロールする要素の**直下の子**に並べる（目次から `scroll_to_top_of_item` で飛ぶため）。
                                 // 行長は子ごとの max_w で抑える（左寄せ・センタリングはしない）。
    let front_matter = front_matter.filter(|front_matter| !front_matter.entries.is_empty());
    let first_block = usize::from(front_matter.is_some());
    let contents = toc_entries(blocks, first_block);
    let column = |element: AnyElement| div().max_w(px(860.)).child(element);
    let body = div()
        .id("markdown-preview")
        .size_full()
        .overflow_y_scroll()
        .track_scroll(scroll)
        .px(px(32.))
        .py(px(22.))
        .flex()
        .flex_col()
        .gap(px(11.))
        .text_size(px(prose))
        .line_height(px(prose * 1.65))
        .text_color(theme.fg0)
        .children(
            front_matter
                .map(|front_matter| column(render_front_matter(front_matter, theme, font_size))),
        )
        .children(blocks.iter().cloned().map(|block| {
            let element = match &block {
                markdown::Block::Paragraph { text, .. } if is_toc_marker(text) => {
                    render_toc(&contents, theme, scroll)
                }
                _ => render_block(block, theme, font_size, &code_font, base_dir, &build),
            };
            column(element)
        }));
    // 本文の上に右端のスクロールバーを重ねる（本文の右 padding 32px の中に収まる＝本文を隠さない）。
    let element = div()
        .relative()
        .size_full()
        .child(body)
        .child(render_scrollbar(scroll, scrollbar_grab, theme))
        .into_any_element();
    (element, build.regions.into_inner())
}

/// 右端のスクロールバー（エディタの `.scrollmap` と同じ幅・左罫線・帯の色。マークは無し）。
/// 本文が収まっている時は何も描かず、押しても本文へ素通しする（バーを出さない）。
/// 帯の位置と長さ・ドラッグの逆算はエディタと同じ式（[`crate::scrollbar_thumb_geometry`]）を使う。
/// 帯を掴めばその点を保ったまま流し、帯の外を押せば帯の中央がそこへ来るよう飛ぶ（エディタと同じ）。
/// ホイールは素通しして本文が今までどおりスクロールする。
fn render_scrollbar(
    scroll: &ScrollHandle,
    grab: &Rc<Cell<Option<f32>>>,
    theme: &Theme,
) -> AnyElement {
    let (border_color, thumb_color) = (theme.border, theme.fg0.alpha(0.09));
    let scroll = scroll.clone();
    let grab = grab.clone();
    canvas(
        // 兄弟の本文が先に prepaint される＝ここで読むスクロール量は今のフレームのもの。
        {
            let scroll = scroll.clone();
            move |track: Bounds<Pixels>, window: &mut Window, _cx: &mut App| {
                let geometry = thumb_for(&scroll, track)?;
                let hitbox = window.insert_hitbox(track, HitboxBehavior::BlockMouseExceptScroll);
                Some((geometry, hitbox))
            }
        },
        move |track, state, window, _cx| {
            let Some(((thumb_top, thumb_height), hitbox)) = state else {
                grab.set(None);
                return;
            };
            window.set_cursor_style(CursorStyle::Arrow, &hitbox);
            window.paint_quad(fill(
                Bounds::new(track.origin, size(px(1.), track.size.height)),
                border_color,
            ));
            window.paint_quad(
                fill(
                    Bounds::new(
                        point(track.left() + px(1.), track.top() + px(thumb_top)),
                        size(track.size.width - px(2.), px(thumb_height)),
                    ),
                    thumb_color,
                )
                .corner_radii(px(3.)),
            );

            window.on_mouse_event({
                let (scroll, grab) = (scroll.clone(), grab.clone());
                move |event: &MouseDownEvent, phase, window, cx| {
                    if phase != DispatchPhase::Bubble
                        || event.button != MouseButton::Left
                        || !hitbox.is_hovered(window)
                    {
                        return;
                    }
                    let relative_y = f32::from(event.position.y - track.top());
                    let offset = if relative_y >= thumb_top && relative_y < thumb_top + thumb_height
                    {
                        relative_y - thumb_top
                    } else {
                        thumb_height / 2.0
                    };
                    grab.set(Some(offset));
                    drag_to(&scroll, track, offset, event.position.y);
                    cx.stop_propagation();
                    window.refresh();
                }
            });
            window.on_mouse_event({
                let (scroll, grab) = (scroll.clone(), grab.clone());
                move |event: &MouseMoveEvent, phase, window, cx| {
                    let Some(offset) = grab.get() else {
                        return;
                    };
                    if phase != DispatchPhase::Bubble {
                        return;
                    }
                    if event.pressed_button != Some(MouseButton::Left) {
                        // ウィンドウの外で離された等で MouseUp を取りこぼした時の後始末。
                        grab.set(None);
                        return;
                    }
                    drag_to(&scroll, track, offset, event.position.y);
                    cx.stop_propagation();
                    window.refresh();
                }
            });
            window.on_mouse_event(move |event: &MouseUpEvent, phase, _window, _cx| {
                if phase == DispatchPhase::Bubble && event.button == MouseButton::Left {
                    grab.set(None);
                }
            });
        },
    )
    .absolute()
    .top_0()
    .right_0()
    .h_full()
    .w(px(crate::SCROLLMAP_WIDTH))
    .into_any_element()
}

/// 今のスクロール量から見た帯（track 内の上端, 高さ）。本文が収まっていれば None。
pub(crate) fn thumb_for(scroll: &ScrollHandle, track: Bounds<Pixels>) -> Option<(f32, f32)> {
    let viewport = f32::from(scroll.bounds().size.height);
    let max_scroll = f32::from(scroll.max_offset().y);
    crate::scrollbar_thumb_geometry(
        f32::from(track.size.height),
        viewport,
        viewport + max_scroll,
        -f32::from(scroll.offset().y),
    )
}

/// 掴んだ点（帯の上端からの距離 `grab`）がポインタの高さ `pointer_y` に来るよう流す。
fn drag_to(scroll: &ScrollHandle, track: Bounds<Pixels>, grab: f32, pointer_y: Pixels) {
    let Some((_, thumb_height)) = thumb_for(scroll, track) else {
        return;
    };
    let thumb_top = f32::from(pointer_y - track.top()) - grab;
    let scroll_top = crate::scroll_top_for_thumb(
        thumb_top,
        f32::from(track.size.height),
        thumb_height,
        f32::from(scroll.max_offset().y),
    );
    let offset = scroll.offset();
    scroll.set_offset(point(offset.x, px(-scroll_top)));
}

/// 目次の印（段落が `[toc]` / `[[toc]]` だけ・大文字小文字は問わない・O29）。Typora や markdown-it の
/// 書き方に合わせる。
pub(crate) fn is_toc_marker(text: &str) -> bool {
    let text = text.trim().to_ascii_lowercase();
    text == "[toc]" || text == "[[toc]]"
}

/// 目次の 1 行（`child` = スクロールする要素の中での子の番号）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TocEntry {
    pub(crate) child: usize,
    pub(crate) level: u8,
    pub(crate) text: String,
}

/// 目次に載せる見出し（h1〜h4）。`first_block` = 最初のブロックの子の番号（front matter の表が
/// あれば 1）。
pub(crate) fn toc_entries(blocks: &[markdown::Block], first_block: usize) -> Vec<TocEntry> {
    blocks
        .iter()
        .enumerate()
        .filter_map(|(index, block)| match block {
            markdown::Block::Heading { level, text, .. } if *level <= 4 => Some(TocEntry {
                child: first_block + index,
                level: *level,
                text: text.clone(),
            }),
            _ => None,
        })
        .collect()
}

/// 目次（O29）: 見出しを字下げで並べ、押すとその見出しが上に来るまで流す。色は付けない
/// （fg1・hover で fg0）。見出しが無ければ「見出しがありません」。
fn render_toc(entries: &[TocEntry], theme: &Theme, scroll: &ScrollHandle) -> AnyElement {
    let top = entries.iter().map(|entry| entry.level).min().unwrap_or(1);
    let (fg0, fg1, fg2) = (theme.fg0, theme.fg1, theme.fg2);
    div()
        .flex()
        .flex_col()
        .gap(px(2.))
        .py(px(4.))
        .child(
            div()
                .text_size(px(11.))
                .text_color(fg2)
                .child(SharedString::from(i18n::t!("editor.toc"))),
        )
        .when(entries.is_empty(), |element| {
            element.child(
                div()
                    .text_color(fg2)
                    .child(SharedString::from(i18n::t!("editor.toc_empty"))),
            )
        })
        .children(entries.iter().map(|entry| {
            let scroll = scroll.clone();
            let child = entry.child;
            div()
                .id(("toc", entry.child))
                .pl(px(f32::from(entry.level - top) * 14.))
                .text_color(fg1)
                .cursor_pointer()
                .hover(move |style| style.text_color(fg0))
                .on_click(move |_, window, _cx| {
                    scroll.scroll_to_top_of_item(child);
                    window.refresh();
                })
                .child(SharedString::from(entry.text.clone()))
        }))
        .into_any_element()
}

/// front matter の表（O29）: キー（fg2・固定幅）と値（fg1）の 2 列を枠で囲む。本文より一回り小さく、
/// 色は付けない（識別に集約）。長い値は折り返す。
fn render_front_matter(
    front_matter: &markdown::FrontMatter,
    theme: &Theme,
    font_size: f32,
) -> AnyElement {
    let size = font_size - 0.5;
    div()
        .flex()
        .flex_col()
        .gap(px(3.))
        .px(px(11.))
        .py(px(8.))
        .rounded(px(6.))
        .border_1()
        .border_color(theme.border)
        .text_size(px(size))
        .line_height(px(size * 1.5))
        .children(front_matter.entries.iter().map(|(key, value)| {
            div()
                .flex()
                .gap(px(12.))
                .child(
                    div()
                        .flex_none()
                        .w(px(120.))
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .text_ellipsis()
                        .text_color(theme.fg2)
                        .child(SharedString::from(key.clone())),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .text_color(theme.fg1)
                        .child(SharedString::from(value.clone())),
                )
        }))
        .into_any_element()
}

/// 1 ブロックを GPUI 要素へ。`render_markdown`（agent_panel）と同じトークンを使う。
fn render_block(
    block: markdown::Block,
    theme: &Theme,
    font_size: f32,
    code_font: &SharedString,
    base_dir: Option<&Path>,
    build: &Build,
) -> AnyElement {
    match block {
        markdown::Block::Heading { level, text, spans } => div()
            .when(level <= 2, |element| element.pt(px(6.)))
            .text_size(px(heading_size(level)))
            .font_weight(if level == 1 {
                FontWeight::BOLD
            } else {
                FontWeight::SEMIBOLD
            })
            .text_color(theme.fg0)
            .child(linked_text(text, &spans, theme, build, RegionKind::Block))
            .into_any_element(),
        markdown::Block::Paragraph { text, spans } => div()
            .child(linked_text(text, &spans, theme, build, RegionKind::Block))
            .into_any_element(),
        markdown::Block::Code { lang, text } if is_mermaid(lang.as_deref()) => {
            render_mermaid(text, theme, font_size, code_font, build)
        }
        markdown::Block::Code { lang, text } => {
            let language = lang.as_deref().and_then(lang::LanguageId::from_name);
            render_code(text, language, None, theme, font_size, code_font, build)
        }
        markdown::Block::ListItem {
            depth,
            marker,
            text,
            spans,
        } => {
            let bullet: SharedString = match marker {
                markdown::ListMarker::Bullet => "•".into(),
                markdown::ListMarker::Ordered(number) => format!("{number}.").into(),
                markdown::ListMarker::Task(true) => "☑".into(),
                markdown::ListMarker::Task(false) => "☐".into(),
            };
            div()
                .flex()
                .gap(px(8.))
                .pl(px(2.0 + depth as f32 * 20.0))
                .child(div().flex_none().text_color(theme.fg2).child(bullet))
                .child(div().flex_1().min_w_0().child(linked_text(
                    text,
                    &spans,
                    theme,
                    build,
                    RegionKind::ListItem,
                )))
                .into_any_element()
        }
        markdown::Block::Rule => div()
            .my(px(6.))
            .h(px(1.))
            .bg(theme.border)
            .into_any_element(),
        markdown::Block::Image { source, alt } => render_image(source, alt, theme, base_dir),
        markdown::Block::Table {
            alignments,
            head,
            rows,
        } => render_table(alignments, head, rows, theme, font_size, build),
    }
}

/// コードブロック（ハイライト・範囲選択・右上のコピーボタン）。`notice` は本文の上に出す一行
/// （mermaid の図を描けなかった時のエラー）。
fn render_code(
    text: String,
    language: Option<lang::LanguageId>,
    notice: Option<AnyElement>,
    theme: &Theme,
    font_size: f32,
    code_font: &SharedString,
    build: &Build,
) -> AnyElement {
    let highlights = code_highlights(theme, language, &text);
    let index = build.next_code();
    let copy_button = code_copy_button(
        index,
        text.clone(),
        build.copied_code == Some(index),
        i18n::t!("editor.code_copy_tip").into(),
        px(5.),
        theme,
        build,
    );
    div()
        .relative()
        .group("markdown-code")
        .flex()
        .flex_col()
        .my(px(2.))
        .rounded(px(6.))
        .bg(theme.bg2)
        .border_1()
        .border_color(theme.border)
        .px(px(11.))
        .py(px(9.))
        .font_family(code_font.clone())
        .text_size(px(font_size))
        .line_height(px(font_size * 1.5))
        .text_color(theme.fg0)
        .children(notice)
        .child(build.selectable(text, highlights, Vec::new(), RegionKind::Block))
        .child(copy_button)
        .into_any_element()
}

/// mermaid のブロック（D05）。描けた図はコードブロックと同じ枠の中に画像で出し（本文幅を超える
/// 図は縮める）、右上のコピーボタンはソースを写す。描けなければ落とさずに、エラーの一行と
/// 元のコード（ふつうのコードブロック＝選べる・写せる）を出す。
fn render_mermaid(
    text: String,
    theme: &Theme,
    font_size: f32,
    code_font: &SharedString,
    build: &Build,
) -> AnyElement {
    let error = match build.diagrams.get(&text) {
        Some(Diagram::Rendered(image)) => {
            let index = build.next_code();
            // 右上は [⧉ コピー][⤢ 拡大]（拡大は図にだけ出す・コピーはその左へ寄せる）。
            let zoom_button = mermaid_zoom_button(index, text.clone(), theme, build);
            let copy_button = code_copy_button(
                index,
                text,
                build.copied_code == Some(index),
                i18n::t!("editor.mermaid_copy_tip").into(),
                px(5. + CODE_BUTTON_SIZE + 4.),
                theme,
                build,
            );
            return div()
                .relative()
                .group("markdown-code")
                .my(px(2.))
                .rounded(px(6.))
                .bg(theme.bg2)
                .border_1()
                .border_color(theme.border)
                .p(px(11.))
                .flex()
                .justify_center()
                .child(
                    img(ImageSource::Render(image.clone()))
                        .max_w_full()
                        .object_fit(ObjectFit::ScaleDown),
                )
                .child(copy_button)
                .child(zoom_button)
                .into_any_element();
        }
        Some(Diagram::Failed(error)) => error.clone(),
        // sync 前（描画の順が崩れた時の保険）: ソースをそのまま見せる。
        None => SharedString::default(),
    };
    let notice = (!error.is_empty()).then(|| {
        div()
            .mb(px(6.))
            .pb(px(6.))
            .border_b_1()
            .border_color(theme.border)
            .font_family(build.ui_font.clone())
            .text_size(px(12.5))
            .line_height(px(18.))
            .text_color(theme.err)
            .child(SharedString::from(format!(
                "⚠ {}: {}",
                i18n::t!("editor.mermaid_error"),
                error
            )))
            .into_any_element()
    });
    render_code(text, None, notice, theme, font_size, code_font, build)
}

/// GFM 表。列幅は内容比（[`markdown::table_columns`]）で `w(relative(..))` + 短い列の
/// `min_w` を当てる（GPUI にテーブルレイアウトが無いため）。装飾は罫線 = theme.border と
/// ヘッダ行の bg2 のみ（色は識別に集約・UI-SPEC）。セル数が列数に満たない行は空セルで埋める。
fn render_table(
    alignments: Vec<markdown::TableAlign>,
    head: Vec<markdown::TableCell>,
    rows: Vec<Vec<markdown::TableCell>>,
    theme: &Theme,
    font_size: f32,
    build: &Build,
) -> AnyElement {
    let layout = markdown::table_columns(&head, &rows);
    let columns = layout.len();
    // 表示幅 1 単位 → px 換算（ASCII 1 文字 ≒ 0.75em（折り返し余裕込み））。左右 padding ぶんを足す。
    let unit = font_size * 0.75;
    let render_row = |mut cells: Vec<markdown::TableCell>, header: bool| {
        cells.resize_with(columns, || markdown::TableCell {
            text: String::new(),
            spans: Vec::new(),
        });
        div()
            .flex()
            .w_full()
            .when(header, |row| {
                row.bg(theme.bg2)
                    .rounded_t(px(5.))
                    .font_weight(FontWeight::SEMIBOLD)
            })
            .when(!header, |row| row.border_t_1().border_color(theme.border))
            .children(cells.into_iter().enumerate().map(|(index, cell)| {
                let mut element = div()
                    .w(relative(layout[index].fraction))
                    .min_w(px(layout[index].min_units * unit + 18.))
                    .px(px(9.))
                    .py(px(5.))
                    .when(index > 0, |cell| {
                        cell.border_l_1().border_color(theme.border)
                    });
                element = match alignments.get(index) {
                    Some(markdown::TableAlign::Center) => element.text_center(),
                    Some(markdown::TableAlign::Right) => element.text_right(),
                    _ => element,
                };
                let kind = RegionKind::Cell {
                    row_start: index == 0,
                };
                element.child(linked_text(cell.text, &cell.spans, theme, build, kind))
            }))
    };
    div()
        .my(px(2.))
        .rounded(px(6.))
        .border_1()
        .border_color(theme.border)
        .child(render_row(head, true))
        .children(rows.into_iter().map(|cells| render_row(cells, false)))
        .into_any_element()
}

/// 画像ブロック。ローカルは base_dir 基準で解決したパス、http(s) は URI をそのまま `img()` へ
/// （URI は既定 NullHttpClient だと読み込み失敗 → fallback で alt を出す＝安全に劣化）。
/// 解決できない相対パス（無題バッファ・remote の .md）も alt テキストへフォールバックする。
fn render_image(source: String, alt: String, theme: &Theme, base_dir: Option<&Path>) -> AnyElement {
    let image_source: Option<ImageSource> =
        if source.starts_with("http://") || source.starts_with("https://") {
            Some(source.clone().into())
        } else {
            let path = Path::new(&source);
            let resolved: Option<PathBuf> = if path.is_absolute() {
                Some(path.to_path_buf())
            } else {
                base_dir.map(|base| base.join(path))
            };
            resolved
                .filter(|path| path.is_file())
                .map(ImageSource::from)
        };
    let placeholder = {
        let text: SharedString = if alt.is_empty() {
            source.clone().into()
        } else {
            alt.clone().into()
        };
        let color = theme.fg2;
        move || {
            div()
                .flex()
                .gap(px(6.))
                .text_color(color)
                .child("🖼")
                .child(StyledText::new(text.clone()))
                .into_any_element()
        }
    };
    match image_source {
        Some(image_source) => div()
            .my(px(2.))
            .child(
                // サイズ未指定 = 画像の実寸（aspect_ratio 維持）を max_w で本文幅に収める。
                // 高さは幅×アスペクト比で決まるので上限を付けない（付けると要素箱と描画の比が
                // ずれてレターボックスの空白が出る）。縦長画像はスクロールで読む（Zed と同じ）。
                img(image_source)
                    .max_w_full()
                    .object_fit(ObjectFit::ScaleDown)
                    .with_fallback(placeholder),
            )
            .into_any_element(),
        None => placeholder(),
    }
}

/// インライン装飾（byte レンジ→HighlightStyle）。`streaming_md_highlights`（agent_panel）と同一の対応。
fn md_highlights(theme: &Theme, spans: &[markdown::Span]) -> Vec<(Range<usize>, HighlightStyle)> {
    spans
        .iter()
        .map(|span| {
            let style = match &span.kind {
                markdown::SpanKind::Strong => HighlightStyle {
                    font_weight: Some(FontWeight::BOLD),
                    ..Default::default()
                },
                markdown::SpanKind::Emphasis => HighlightStyle {
                    font_style: Some(FontStyle::Italic),
                    ..Default::default()
                },
                markdown::SpanKind::Strikethrough => HighlightStyle {
                    strikethrough: Some(StrikethroughStyle {
                        thickness: px(1.),
                        color: Some(theme.fg2),
                    }),
                    ..Default::default()
                },
                // インラインコードは HighlightStyle に font-family が無く mono 化できないため
                // 色（syn-mac）+ 薄背景で表現する（agent_panel と同じ割り切り）。
                markdown::SpanKind::Code => HighlightStyle {
                    color: Some(theme.syntax.macro_),
                    background_color: Some(theme.bg3),
                    ..Default::default()
                },
                markdown::SpanKind::Link { .. } => HighlightStyle {
                    color: Some(theme.syntax.function),
                    underline: Some(UnderlineStyle {
                        thickness: px(1.),
                        color: Some(theme.syntax.function),
                        wavy: false,
                    }),
                    ..Default::default()
                },
            };
            (span.range.clone(), style)
        })
        .collect()
}

/// コードブロックの tree-sitter ハイライト（`streaming_syntax_highlights` と同一の色対応）。
/// キャッシュは持たない（プレビュー中は点滅停止で idle 再描画が無い＝再構築は toggle/編集時のみ）。
fn code_highlights(
    theme: &Theme,
    language: Option<lang::LanguageId>,
    text: &str,
) -> Vec<(Range<usize>, HighlightStyle)> {
    let Some(language) = language else {
        return Vec::new();
    };
    let Some(highlighter) = lang::Highlighter::for_language(language) else {
        return Vec::new();
    };
    highlighter
        .highlight(text)
        .into_iter()
        .map(|span| {
            let color = match span.kind {
                lang::HighlightKind::Keyword | lang::HighlightKind::Heading => theme.syntax.keyword,
                lang::HighlightKind::Function | lang::HighlightKind::Link => theme.syntax.function,
                lang::HighlightKind::Type | lang::HighlightKind::Strong => theme.syntax.type_,
                lang::HighlightKind::String | lang::HighlightKind::Code => theme.syntax.string,
                lang::HighlightKind::Number => theme.syntax.number,
                lang::HighlightKind::Comment => theme.syntax.comment,
                lang::HighlightKind::Macro | lang::HighlightKind::Emphasis => theme.syntax.macro_,
                lang::HighlightKind::Punctuation => theme.syntax.punctuation,
            };
            (
                span.range,
                HighlightStyle {
                    color: Some(color),
                    ..Default::default()
                },
            )
        })
        .collect()
}

/// コードブロック右上のボタンの一辺。
const CODE_BUTTON_SIZE: f32 = 22.;

/// mermaid の図の拡大ボタン（コピーボタンの右・hover で出る・Lucide `maximize`）。押すと図を
/// ウィンドウ大のダイアログで開く（[`crate::mermaid_zoom`]）。押下はドラッグ選択の起点にしない。
fn mermaid_zoom_button(index: usize, source: String, theme: &Theme, build: &Build) -> AnyElement {
    let on_zoom = build.on_zoom_mermaid.clone();
    let (fg0, bg3) = (theme.fg0, theme.bg3);
    div()
        .id(("markdown-mermaid-zoom", index))
        .group("markdown-mermaid-zoom")
        .absolute()
        .top(px(5.))
        .right(px(5.))
        .invisible()
        .group_hover("markdown-code", |style| style.visible())
        .size(px(CODE_BUTTON_SIZE))
        .flex()
        .items_center()
        .justify_center()
        .rounded(px(5.))
        .border_1()
        .border_color(theme.border)
        .bg(theme.bg1)
        .text_color(theme.fg2)
        .cursor_pointer()
        .hover(move |style| style.text_color(fg0).bg(bg3))
        .tooltip(ui::Tooltip::text(
            i18n::t!("editor.mermaid_zoom_tip"),
            theme.clone(),
        ))
        .on_mouse_down(MouseButton::Left, move |_, window, cx| {
            cx.stop_propagation();
            on_zoom(source.clone(), window, cx);
        })
        .child(
            gpui::svg()
                .path("icons/maximize.svg")
                .size(px(12.))
                .text_color(theme.fg2)
                .group_hover("markdown-mermaid-zoom", move |style| style.text_color(fg0)),
        )
        .into_any_element()
}

/// コードブロック右上のコピーボタン（hover で出る・agent_panel の transcript と同じ ⧉ と置き方）。
/// 押すと中身（フェンスと言語名を除いた本文）を親へ渡し、`copied` の間は「✓ コピーしました」を
/// hover 無しでも出し続ける。押下はドラッグ選択の起点にしない（stop_propagation）。
fn code_copy_button(
    index: usize,
    text: String,
    copied: bool,
    tip: SharedString,
    right: Pixels,
    theme: &Theme,
    build: &Build,
) -> AnyElement {
    let on_copy = build.on_copy_code.clone();
    let (fg0, fg2, bg1, bg3) = (theme.fg0, theme.fg2, theme.bg1, theme.bg3);
    let label: SharedString = if copied {
        format!("✓ {}", i18n::t!("editor.code_copied")).into()
    } else {
        "⧉".into()
    };
    div()
        .id(("markdown-code-copy", index))
        .absolute()
        .top(px(5.))
        .right(right)
        .when(!copied, |button| {
            button
                .invisible()
                .group_hover("markdown-code", |style| style.visible())
                .w(px(CODE_BUTTON_SIZE))
                .justify_center()
        })
        .when(copied, |button| button.px(px(7.)))
        .h(px(CODE_BUTTON_SIZE))
        .flex()
        .items_center()
        .rounded(px(5.))
        .border_1()
        .border_color(theme.border)
        .bg(bg1)
        .font_family(build.ui_font.clone())
        .text_size(px(12.))
        .line_height(px(20.))
        .text_color(fg2)
        .cursor_pointer()
        .hover(move |style| style.text_color(fg0).bg(bg3))
        .when(!copied, |button| {
            button.tooltip(ui::Tooltip::text(tip, theme.clone()))
        })
        .on_mouse_down(MouseButton::Left, move |_, window, cx| {
            cx.stop_propagation();
            on_copy(index, text.clone(), window, cx);
        })
        .child(label)
        .into_any_element()
}

/// 装飾付きテキスト。重なり（`***太字斜体***` は Strong と Emphasis が同レンジ、`**`コード`**` は
/// Strong が Code を内包）と選択の背景を [`gpui::combine_highlights`] で非重複・昇順の run へ畳んでから
/// 渡す。これを怠ると `with_highlights` の前提（ソート済み非重複）が崩れ layout_line が split_at で abort する。
/// レンジ端点は [`markdown::parse`] が文字境界を保証済み（unit test）・選択はヒットテスト由来で
/// 文字境界に丸め済み＝ snap 不要。
fn build_styled_text(
    text: SharedString,
    highlights: Vec<(Range<usize>, HighlightStyle)>,
    selection: Option<(Range<usize>, HighlightStyle)>,
) -> StyledText {
    let highlights = gpui::combine_highlights(highlights, selection).collect::<Vec<_>>();
    let mut styled = StyledText::new(text);
    if !highlights.is_empty() {
        styled = styled.with_highlights(highlights);
    }
    styled
}

/// 本文のテキスト（選べる）。リンク（`[text](dest)`）を含む時だけ押せる形（[`InteractiveText`]・指カーソル）
/// にし、押された行き先を親へ渡す。
fn linked_text(
    text: String,
    spans: &[markdown::Span],
    theme: &Theme,
    build: &Build,
    kind: RegionKind,
) -> AnyElement {
    let targets: Vec<(Range<usize>, String)> = spans
        .iter()
        .filter_map(|span| match &span.kind {
            markdown::SpanKind::Link { destination } if !span.range.is_empty() => {
                Some((span.range.clone(), destination.clone()))
            }
            _ => None,
        })
        .collect();
    build.selectable(text, md_highlights(theme, spans), targets, kind)
}

#[cfg(test)]
mod toc_tests {
    use super::*;

    #[test]
    fn toc_markers_and_entries() {
        assert!(is_toc_marker("[toc]"));
        assert!(is_toc_marker(" [[TOC]] "));
        assert!(!is_toc_marker("[toc] please"));
        let blocks = markdown::parse("# A\n\n[toc]\n\n## B\n\ntext\n\n##### deep\n");
        assert_eq!(
            toc_entries(&blocks, 1),
            vec![
                TocEntry {
                    child: 1,
                    level: 1,
                    text: "A".to_string()
                },
                TocEntry {
                    child: 3,
                    level: 2,
                    text: "B".to_string()
                },
            ],
            "h5 は載せない・子の番号は front matter の分ずれる"
        );
    }
}

#[cfg(test)]
mod selection_tests {
    use super::*;

    fn point(region: usize, offset: usize) -> PreviewPoint {
        PreviewPoint { region, offset }
    }

    /// 見出し・箇条書き・コード・表を並べた時の (文字列, 区切り) 列（描画が積むのと同じ規則）。
    fn sample() -> Vec<(&'static str, &'static str)> {
        let regions = [
            ("Title", RegionKind::Block),
            ("one", RegionKind::ListItem),
            ("two", RegionKind::ListItem),
            ("fn main() {}\n    run();", RegionKind::Block),
            ("a", RegionKind::Cell { row_start: true }),
            ("b", RegionKind::Cell { row_start: false }),
            ("1", RegionKind::Cell { row_start: true }),
            ("2", RegionKind::Cell { row_start: false }),
            ("after", RegionKind::Block),
        ];
        let mut previous = None;
        regions
            .into_iter()
            .map(|(text, kind)| {
                let separator = region_separator(previous, kind);
                previous = Some(kind);
                (text, separator)
            })
            .collect()
    }

    #[test]
    fn copies_across_blocks_in_document_order() {
        let regions = sample();
        assert_eq!(
            selected_text(regions.iter().copied(), point(0, 0), point(8, 5)).as_deref(),
            Some("Title\n\none\ntwo\n\nfn main() {}\n    run();\n\na\tb\n1\t2\n\nafter"),
            "見出し→箇条書き（改行 1 つ）→コード（中身そのまま）→表（タブと改行）→段落"
        );
        // 途中から途中まで: 頭の区切りは付けず、端は offset で切る。
        assert_eq!(
            selected_text(regions.iter().copied(), point(0, 2), point(3, 2)).as_deref(),
            Some("tle\n\none\ntwo\n\nfn")
        );
        // 1 つの文字列の中だけ。
        assert_eq!(
            selected_text(regions.iter().copied(), point(3, 3), point(3, 7)).as_deref(),
            Some("main")
        );
        // 文字列の末尾から始まる選択は、次の文字列の頭から（区切りを先頭に付けない）。
        assert_eq!(
            selected_text(regions.iter().copied(), point(1, 3), point(2, 3)).as_deref(),
            Some("two")
        );
        // 何も含まなければ None。
        assert_eq!(
            selected_text(regions.iter().copied(), point(1, 3), point(2, 0)),
            None
        );
    }

    #[test]
    fn offsets_are_clamped_to_length_and_char_boundaries() {
        let regions = [("日本語", ""), ("abc", "\n\n")];
        // 2 は「日」の途中 → 0 へ、99 は長さへ丸める。
        assert_eq!(
            selected_text(regions, point(0, 2), point(1, 99)).as_deref(),
            Some("日本語\n\nabc")
        );
        assert_eq!(
            selected_text(regions, point(0, 3), point(0, 7)).as_deref(),
            Some("本")
        );
    }

    #[test]
    fn selection_is_normalized_and_empty_is_none() {
        let mut selection = PreviewSelection::default();
        assert_eq!(selection.normalized(), None);
        selection.range = Some((point(2, 1), point(0, 4)));
        assert_eq!(selection.normalized(), Some((point(0, 4), point(2, 1))));
        selection.range = Some((point(1, 1), point(1, 1)));
        assert_eq!(selection.normalized(), None, "押しただけは選択ではない");
        assert!(!selection.select_all(), "文字列が無ければ全選択しない");
        assert!(selection.clear());
        assert!(!selection.clear());
    }
}
