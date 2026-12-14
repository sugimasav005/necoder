//! Markdown プレビューの mermaid の図を、ウィンドウとほぼ同じ大きさのダイアログで拡大して見る。
//!
//! 図の右上の拡大ボタン（コピーの右）で開く。開いた時は全体が収まる倍率（[`fit_zoom`]）で、
//! `−` / `＋` で段階的に倍率を変え（[`ZOOM_STEPS`]・下限 [`MIN_ZOOM`]・上限 [`MAX_ZOOM`]）、
//! 枠より大きい時はドラッグ（またはホイール）で表示位置を動かす。× / Esc / 外側で閉じる。
//!
//! 画像はプレビューの物（等倍で描いた物）を引き伸ばすとぼやけるので、開いた時に同じソースを
//! 高い解像度で描き直して持つ（画素数に上限・閉じたら GPU の atlas から外す）。
//! ダイアログは Editor のキー文脈の外に置く＝開いている間は打鍵が後ろの本文へ届かない。

use std::sync::Arc;

use gpui::{
    anchored, deferred, div, point, prelude::*, px, size, AnyElement, App, Context, CursorStyle,
    FocusHandle, KeyDownEvent, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, Pixels,
    Point, RenderImage, ScrollEvent, SharedString, Size, Window,
};
use theme_core::Theme;

use crate::mermaid_diagram::{self, Diagram};
use crate::EditorView;

/// 倍率の下限・上限（図の等倍 = 1.0 に対して）。全体を収める倍率が下限より小さい巨大な図だけは
/// その倍率まで縮められる（開いた時に全体が見えることを優先）。
pub(crate) const MIN_ZOOM: f32 = 0.25;
pub(crate) const MAX_ZOOM: f32 = 4.0;
/// `−` / `＋` で辿る倍率の段。
pub(crate) const ZOOM_STEPS: [f32; 13] = [
    0.25, 0.33, 0.5, 0.67, 0.75, 0.9, 1.0, 1.25, 1.5, 2.0, 2.5, 3.0, 4.0,
];
/// 全体を収める時に小さな図を引き伸ばす上限（小さな図が画面いっぱいに膨らまない）。
const FIT_MAX: f32 = 2.0;

/// ダイアログの外周の余白・見出しの帯の高さ・図の周りの余白。
const MARGIN: f32 = 24.;
const HEADER_HEIGHT: f32 = 40.;
const FIT_PADDING: f32 = 24.;
/// 高い解像度で描き直す時の上限（長辺の画素・総画素）。GPU の texture と idle メモリの予算のため。
const MAX_RASTER_SIDE: f32 = 8192.;
const MAX_RASTER_PIXELS: f32 = 16_000_000.;

/// 開いているダイアログの状態（EditorView が持つ）。
pub(crate) struct MermaidZoom {
    source: String,
    image: Arc<RenderImage>,
    /// `image` をこのダイアログ用に描いたか（プレビューの画像を借りているなら閉じても手放さない）。
    owned: bool,
    /// 図を描いた配色（テーマが変われば描き直す）。
    palette: String,
    /// 等倍（倍率 1.0）での図の大きさ。
    natural: Size<Pixels>,
    /// None = 全体を収める倍率（窓の大きさが変われば追従する）。
    zoom: Option<f32>,
    /// 図の左上の、図の枠の左上からの位置（`zoom` が Some の時だけ使う）。
    offset: Point<Pixels>,
    /// ドラッグ中: (押した所, その時の offset)。
    drag: Option<(Point<Pixels>, Point<Pixels>)>,
    /// 最後に描いた時の図の枠の大きさ（ボタンとドラッグの計算に使う）。
    body: Size<Pixels>,
    focus: FocusHandle,
}

/// 全体が収まる倍率（枠の内側に余白を取る）。小さな図は [`FIT_MAX`] までしか引き伸ばさない。
pub(crate) fn fit_zoom(natural: Size<Pixels>, body: Size<Pixels>) -> f32 {
    let natural_width = f32::from(natural.width).max(1.);
    let natural_height = f32::from(natural.height).max(1.);
    let width = (f32::from(body.width) - FIT_PADDING * 2.).max(1.);
    let height = (f32::from(body.height) - FIT_PADDING * 2.).max(1.);
    (width / natural_width)
        .min(height / natural_height)
        .min(FIT_MAX)
}

/// 一段拡大した倍率（今より大きい最初の段・上限で止まる）。
pub(crate) fn zoom_in(current: f32) -> f32 {
    ZOOM_STEPS
        .iter()
        .copied()
        .find(|step| *step > current * 1.001)
        .unwrap_or(MAX_ZOOM)
        .min(MAX_ZOOM)
}

/// 一段縮小した倍率（今より小さい最後の段）。`floor`（下限と全体を収める倍率の小さい方）で止まる。
pub(crate) fn zoom_out(current: f32, floor: f32) -> f32 {
    ZOOM_STEPS
        .iter()
        .rev()
        .copied()
        .find(|step| *step < current * 0.999)
        .unwrap_or(floor)
        .max(floor)
        .min(current)
}

/// 図の位置を枠に合わせる: 枠より小さい向きは真ん中に置き、大きい向きは端が枠の内側へ
/// 入り込まない範囲に抑える（図を見失わない）。
pub(crate) fn clamp_offset(
    offset: Point<Pixels>,
    image: Size<Pixels>,
    body: Size<Pixels>,
) -> Point<Pixels> {
    let axis = |offset: Pixels, image: Pixels, body: Pixels| {
        let (offset, image, body) = (f32::from(offset), f32::from(image), f32::from(body));
        px(if image <= body {
            (body - image) / 2.
        } else {
            offset.clamp(body - image, 0.)
        })
    };
    point(
        axis(offset.x, image.width, body.width),
        axis(offset.y, image.height, body.height),
    )
}

/// 図の枠の大きさ（窓の大きさから決まる。ダイアログ = 窓 − 外周の余白、枠 = その中の見出しの下）。
fn body_size(viewport: Size<Pixels>) -> Size<Pixels> {
    size(
        (viewport.width - px(MARGIN * 2. + 2.)).max(px(1.)),
        (viewport.height - px(MARGIN * 2. + 2. + HEADER_HEIGHT)).max(px(1.)),
    )
}

impl MermaidZoom {
    fn floor(&self) -> f32 {
        MIN_ZOOM.min(fit_zoom(self.natural, self.body))
    }

    pub(crate) fn current_zoom(&self) -> f32 {
        self.zoom
            .unwrap_or_else(|| fit_zoom(self.natural, self.body))
    }

    fn scaled(&self, zoom: f32) -> Size<Pixels> {
        size(self.natural.width * zoom, self.natural.height * zoom)
    }

    /// 今の図の左上（枠の左上から）。
    pub(crate) fn current_offset(&self) -> Point<Pixels> {
        let zoom = self.current_zoom();
        clamp_offset(self.offset, self.scaled(zoom), self.body)
    }

    /// 倍率を変える（枠の真ん中に見えている所を真ん中のまま保つ）。
    fn set_zoom(&mut self, zoom: f32) {
        let before = self.current_zoom();
        let offset = self.current_offset();
        let center = point(self.body.width / 2., self.body.height / 2.);
        let ratio = zoom / before;
        let moved = point(
            center.x - (center.x - offset.x) * ratio,
            center.y - (center.y - offset.y) * ratio,
        );
        self.zoom = Some(zoom);
        self.offset = clamp_offset(moved, self.scaled(zoom), self.body);
    }

    pub(crate) fn zoom_in(&mut self) {
        self.set_zoom(zoom_in(self.current_zoom()));
    }

    pub(crate) fn zoom_out(&mut self) {
        let floor = self.floor();
        self.set_zoom(zoom_out(self.current_zoom(), floor));
    }

    pub(crate) fn fit(&mut self) {
        self.zoom = None;
        self.drag = None;
    }

    /// 表示位置を `delta` だけ動かす（ドラッグ・ホイール）。
    fn pan_to(&mut self, offset: Point<Pixels>) {
        let zoom = self.current_zoom();
        self.zoom = Some(zoom);
        self.offset = clamp_offset(offset, self.scaled(zoom), self.body);
    }

    /// 枠より大きく、動かせるか。
    fn pannable(&self) -> bool {
        let image = self.scaled(self.current_zoom());
        image.width > self.body.width || image.height > self.body.height
    }
}

impl EditorView {
    /// 図の拡大ダイアログを開く。プレビューで描けている図だけ（描けなかった図にボタンは出ない）。
    pub(crate) fn open_mermaid_zoom(
        &mut self,
        source: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(Diagram::Rendered(preview)) = self.mermaid_diagrams.get(&source).cloned() else {
            return;
        };
        self.close_mermaid_zoom(window, cx);
        let pixels = preview.size(0);
        let natural = size(
            px(pixels.width.0 as f32 / gpui::SMOOTH_SVG_SCALE_FACTOR),
            px(pixels.height.0 as f32 / gpui::SMOOTH_SVG_SCALE_FACTOR),
        );
        let (image, owned) = match sharp_image(&source, natural, &self.theme, cx) {
            Some(image) => (image, true),
            None => (preview, false),
        };
        let focus = cx.focus_handle();
        focus.focus(window, cx);
        self.mermaid_zoom = Some(MermaidZoom {
            source,
            image,
            owned,
            palette: mermaid_diagram::palette_key(&self.theme),
            natural,
            zoom: None,
            offset: point(px(0.), px(0.)),
            drag: None,
            body: body_size(window.viewport_size()),
            focus,
        });
        cx.notify();
    }

    /// 閉じる（描き直した画像は手放し、フォーカスはエディタへ返す）。
    pub(crate) fn close_mermaid_zoom(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(zoom) = self.mermaid_zoom.take() else {
            return;
        };
        if zoom.owned {
            cx.drop_image(zoom.image, Some(window));
        }
        if zoom.focus.is_focused(window) {
            self.focus_handle.focus(window, cx);
        }
        cx.notify();
    }

    /// 開発用: `NECODER_MERMAID_ZOOM_PROBE=<段数>[,<dx>,<dy>]` で、最初に描けた図の拡大を開き、
    /// ＋ を段数ぶん押してから表示位置を (dx, dy) 動かす（offscreen でダイアログを撮る・起動ごとに 1 回）。
    #[cfg(debug_assertions)]
    pub(crate) fn debug_mermaid_zoom_probe(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        use std::sync::atomic::{AtomicBool, Ordering};
        static PROBED: AtomicBool = AtomicBool::new(false);
        let Ok(spec) = std::env::var("NECODER_MERMAID_ZOOM_PROBE") else {
            return;
        };
        let Some(source) = self.markdown_blocks.iter().find_map(|block| match block {
            markdown::Block::Code { lang, text }
                if mermaid_diagram::is_mermaid(lang.as_deref())
                    && matches!(self.mermaid_diagrams.get(text), Some(Diagram::Rendered(_))) =>
            {
                Some(text.clone())
            }
            _ => None,
        }) else {
            return;
        };
        if PROBED.swap(true, Ordering::SeqCst) {
            return;
        }
        let mut parts = spec
            .split(',')
            .map(|part| part.trim().parse::<f32>().unwrap_or(0.));
        let steps = parts.next().unwrap_or(0.) as usize;
        let (dx, dy) = (parts.next().unwrap_or(0.), parts.next().unwrap_or(0.));
        cx.defer_in(window, move |editor, window, cx| {
            editor.open_mermaid_zoom(source, window, cx);
            if let Some(zoom) = editor.mermaid_zoom.as_mut() {
                for _ in 0..steps {
                    zoom.zoom_in();
                }
                let offset = zoom.current_offset();
                zoom.pan_to(point(offset.x + px(dx), offset.y + px(dy)));
                eprintln!("MERMAID_ZOOM: {:.0}%", zoom.current_zoom() * 100.);
            }
        });
    }

    fn mermaid_zoom_key_down(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(zoom) = self.mermaid_zoom.as_mut() else {
            return;
        };
        let keystroke = &event.keystroke;
        if keystroke.modifiers.control || keystroke.modifiers.platform || keystroke.modifiers.alt {
            return;
        }
        match keystroke.key.as_str() {
            "escape" => {
                cx.stop_propagation();
                self.close_mermaid_zoom(window, cx);
                return;
            }
            "+" | "=" => zoom.zoom_in(),
            "-" => zoom.zoom_out(),
            "0" => zoom.fit(),
            _ => return,
        }
        cx.stop_propagation();
        cx.notify();
    }

    /// ダイアログ（窓全体を覆う背景 + 窓から 24px 内側の枠）。開いていなければ None。
    /// テーマが変わっていたら図を描き直す（ダーク / ライトのどちらでも読めるように）。
    pub(crate) fn render_mermaid_zoom(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let source = self.mermaid_zoom.as_ref()?.source.clone();
        // 本文から図が消えた（別の所で書き換わった）・テーマが変わった: 今の図で開き直す / 閉じる。
        let current = match self.mermaid_diagrams.get(&source) {
            Some(Diagram::Rendered(image)) => Some(image.clone()),
            _ => None,
        };
        let Some(current) = current else {
            self.close_mermaid_zoom(window, cx);
            return None;
        };
        let palette = mermaid_diagram::palette_key(&self.theme);
        let previous = self
            .mermaid_zoom
            .as_ref()
            .filter(|zoom| {
                zoom.palette != palette || (!zoom.owned && !Arc::ptr_eq(&zoom.image, &current))
            })
            .map(|zoom| (zoom.zoom, zoom.offset));
        if let Some((zoom, offset)) = previous {
            self.open_mermaid_zoom(source, window, cx);
            if let Some(reopened) = self.mermaid_zoom.as_mut() {
                reopened.zoom = zoom;
                reopened.offset = offset;
            }
        }
        let viewport = window.viewport_size();
        let zoom_state = self.mermaid_zoom.as_mut()?;
        zoom_state.body = body_size(viewport);
        let zoom = zoom_state.current_zoom();
        let offset = zoom_state.current_offset();
        let image_size = zoom_state.scaled(zoom);
        let pannable = zoom_state.pannable();
        let dragging = zoom_state.drag.is_some();
        let at_max = zoom >= MAX_ZOOM - 0.001;
        let at_min = zoom <= zoom_state.floor() + 0.001;
        let image = zoom_state.image.clone();
        let focus = zoom_state.focus.clone();
        let theme = self.theme.clone();
        let ui_font = self.fonts.ui.clone();

        let header = div()
            .flex_none()
            .h(px(HEADER_HEIGHT))
            .px(px(12.))
            .flex()
            .items_center()
            .gap(px(6.))
            .border_b_1()
            .border_color(theme.border)
            .child(
                div()
                    .text_size(px(12.5))
                    .text_color(theme.fg1)
                    .child(SharedString::from(i18n::t!("editor.mermaid_zoom_title"))),
            )
            .child(
                div()
                    .text_size(px(11.))
                    .text_color(theme.fg2)
                    .child(SharedString::from(i18n::t!("editor.mermaid_zoom_hint"))),
            )
            .child(div().flex_1())
            .child(
                zoom_button("mermaid-zoom-out", "−".into(), !at_min, &theme)
                    .tooltip(ui::Tooltip::text(
                        format!("{}  -", i18n::t!("editor.mermaid_zoom_out")),
                        theme.clone(),
                    ))
                    .on_click(cx.listener(|this, _, _window, cx| {
                        if let Some(zoom) = this.mermaid_zoom.as_mut() {
                            zoom.zoom_out();
                            cx.notify();
                        }
                    })),
            )
            .child(
                div()
                    .id("mermaid-zoom-level")
                    .w(px(48.))
                    .flex()
                    .justify_center()
                    .text_size(px(12.))
                    .text_color(theme.fg1)
                    .child(SharedString::from(format!("{}%", (zoom * 100.).round()))),
            )
            .child(
                zoom_button("mermaid-zoom-in", "＋".into(), !at_max, &theme)
                    .tooltip(ui::Tooltip::text(
                        format!("{}  +", i18n::t!("editor.mermaid_zoom_in")),
                        theme.clone(),
                    ))
                    .on_click(cx.listener(|this, _, _window, cx| {
                        if let Some(zoom) = this.mermaid_zoom.as_mut() {
                            zoom.zoom_in();
                            cx.notify();
                        }
                    })),
            )
            .child(
                zoom_button(
                    "mermaid-zoom-fit",
                    i18n::t!("editor.mermaid_zoom_fit").into(),
                    true,
                    &theme,
                )
                .px(px(8.))
                .tooltip(ui::Tooltip::text(
                    format!("{}  0", i18n::t!("editor.mermaid_zoom_fit_tip")),
                    theme.clone(),
                ))
                .on_click(cx.listener(|this, _, _window, cx| {
                    if let Some(zoom) = this.mermaid_zoom.as_mut() {
                        zoom.fit();
                        cx.notify();
                    }
                })),
            )
            .child(div().w(px(1.)).h(px(18.)).mx(px(4.)).bg(theme.border))
            .child(
                zoom_button("mermaid-zoom-close", SharedString::default(), true, &theme)
                    .child(
                        gpui::svg()
                            .path("icons/x.svg")
                            .size(px(14.))
                            .text_color(theme.fg1),
                    )
                    .tooltip(ui::Tooltip::text(
                        i18n::t!("editor.mermaid_zoom_close"),
                        theme.clone(),
                    ))
                    .on_click(
                        cx.listener(|this, _, window, cx| this.close_mermaid_zoom(window, cx)),
                    ),
            );

        let body = div()
            .id("mermaid-zoom-body")
            .flex_1()
            .min_h_0()
            .relative()
            .overflow_hidden()
            .bg(theme.bg2)
            .cursor(if dragging {
                CursorStyle::ClosedHand
            } else if pannable {
                CursorStyle::OpenHand
            } else {
                CursorStyle::Arrow
            })
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, event: &MouseDownEvent, _window, cx| {
                    if let Some(zoom) = this.mermaid_zoom.as_mut() {
                        if zoom.pannable() {
                            zoom.drag = Some((event.position, zoom.current_offset()));
                            cx.notify();
                        }
                    }
                }),
            )
            .on_scroll(cx.listener(|this, event: &ScrollEvent, window, cx| {
                if let Some(zoom) = this.mermaid_zoom.as_mut() {
                    if zoom.pannable() {
                        let delta = event.delta.pixel_delta(window.line_height());
                        let offset = zoom.current_offset();
                        zoom.pan_to(point(offset.x + delta.x, offset.y + delta.y));
                        cx.notify();
                    }
                }
            }))
            .child(
                gpui::img(gpui::ImageSource::Render(image))
                    .absolute()
                    .left(offset.x)
                    .top(offset.y)
                    .w(image_size.width)
                    .h(image_size.height),
            );

        let on_drag_move = cx.listener(|this, event: &MouseMoveEvent, _window, cx| {
            if let Some(zoom) = this.mermaid_zoom.as_mut() {
                if let Some((start, start_offset)) = zoom.drag {
                    if !event.dragging() {
                        zoom.drag = None;
                    } else {
                        zoom.pan_to(point(
                            start_offset.x + (event.position.x - start.x),
                            start_offset.y + (event.position.y - start.y),
                        ));
                    }
                    cx.notify();
                }
            }
        });
        let end_drag =
            |this: &mut Self, _: &MouseUpEvent, _: &mut Window, cx: &mut Context<Self>| {
                if let Some(zoom) = this.mermaid_zoom.as_mut() {
                    if zoom.drag.take().is_some() {
                        cx.notify();
                    }
                }
            };

        let dialog = div()
            .id("mermaid-zoom-dialog")
            .absolute()
            .left(px(MARGIN))
            .top(px(MARGIN))
            .w(viewport.width - px(MARGIN * 2.))
            .h(viewport.height - px(MARGIN * 2.))
            .flex()
            .flex_col()
            .overflow_hidden()
            .rounded(px(10.))
            .border_1()
            .border_color(theme.border)
            .bg(theme.bg1)
            .shadow(vec![gpui::BoxShadow::new(
                px(0.),
                px(10.),
                gpui::hsla(0., 0., 0., 0.45),
            )
            .blur_radius(px(28.))])
            .font_family(ui_font)
            .text_color(theme.fg0)
            .cursor(CursorStyle::Arrow)
            .occlude()
            .track_focus(&focus)
            .key_context("MermaidZoom")
            .on_key_down(cx.listener(Self::mermaid_zoom_key_down))
            .on_mouse_move(on_drag_move)
            .on_mouse_up(MouseButton::Left, cx.listener(end_drag))
            .on_mouse_up_out(MouseButton::Left, cx.listener(end_drag))
            .child(header)
            .child(body);

        let backdrop = div()
            .id("mermaid-zoom-backdrop")
            .relative()
            .w(viewport.width)
            .h(viewport.height)
            .bg(gpui::rgba(0x00000088))
            .cursor(CursorStyle::Arrow)
            .occlude()
            // ドラッグ中に枠の外へ出ても動かし続ける（外を押した時だけ閉じる）。
            .on_mouse_move(cx.listener(|this, event: &MouseMoveEvent, _window, cx| {
                if let Some(zoom) = this.mermaid_zoom.as_mut() {
                    if let Some((start, start_offset)) = zoom.drag {
                        zoom.pan_to(point(
                            start_offset.x + (event.position.x - start.x),
                            start_offset.y + (event.position.y - start.y),
                        ));
                        cx.notify();
                    }
                }
            }))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, window, cx| this.close_mermaid_zoom(window, cx)),
            )
            .child(dialog);

        Some(
            deferred(anchored().position(point(px(0.), px(0.))).child(backdrop))
                .with_priority(2)
                .into_any_element(),
        )
    }
}

/// 見出しの帯の四角いボタン（26px・枠・hover で bg3 + fg0）。押せない時は 40% で押しても何もしない。
fn zoom_button(
    id: &'static str,
    label: SharedString,
    enabled: bool,
    theme: &Theme,
) -> gpui::Stateful<gpui::Div> {
    let (fg0, bg3) = (theme.fg0, theme.bg3);
    div()
        .id(id)
        .h(px(26.))
        .min_w(px(26.))
        .flex()
        .items_center()
        .justify_center()
        .rounded(px(5.))
        .border_1()
        .border_color(theme.border)
        .text_size(px(13.))
        .text_color(theme.fg1)
        .when(enabled, |button| {
            button
                .cursor_pointer()
                .hover(move |style| style.text_color(fg0).bg(bg3))
        })
        .when(!enabled, |button| button.opacity(0.4))
        .when(!label.is_empty(), |button| button.child(label))
}

/// 拡大用に同じソースを高い解像度で描き直す（上限 [`MAX_ZOOM`] で文字がぼやけない程度・画素数に上限）。
/// プレビューと同じ大きさ以下にしかならない時・描けない時は None（プレビューの画像を使う）。
fn sharp_image(
    source: &str,
    natural: Size<Pixels>,
    theme: &Theme,
    cx: &mut App,
) -> Option<Arc<RenderImage>> {
    let width = f32::from(natural.width).max(1.);
    let height = f32::from(natural.height).max(1.);
    let density = gpui::SMOOTH_SVG_SCALE_FACTOR;
    let scale = MAX_ZOOM
        .min(MAX_RASTER_SIDE / (width.max(height) * density))
        .min((MAX_RASTER_PIXELS / (width * height * density * density)).sqrt());
    if scale <= 1.0 {
        return None;
    }
    let svg = mermaid_diagram::render_svg(source, theme).ok()?;
    cx.svg_renderer()
        .render_single_frame(svg.as_bytes(), scale)
        .ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn steps_stay_within_limits() {
        assert_eq!(zoom_in(1.0), 1.25);
        assert_eq!(zoom_in(1.1), 1.25, "段の間からは次の段へ");
        assert_eq!(zoom_in(MAX_ZOOM), MAX_ZOOM, "上限で止まる");
        assert_eq!(zoom_in(10.0), MAX_ZOOM);
        assert_eq!(zoom_out(1.0, MIN_ZOOM), 0.9);
        assert_eq!(zoom_out(MIN_ZOOM, MIN_ZOOM), MIN_ZOOM, "下限で止まる");
        assert_eq!(
            zoom_out(0.1, 0.1),
            0.1,
            "全体を収める倍率が下限より小さい時はそこで止まる"
        );
        assert_eq!(zoom_out(0.3, 0.1), 0.25);
    }

    #[test]
    fn fit_shows_the_whole_diagram() {
        let body = size(px(1000.), px(600.));
        let wide = fit_zoom(size(px(2000.), px(300.)), body);
        assert!(2000. * wide <= 1000. - FIT_PADDING * 2. + 0.01);
        let tall = fit_zoom(size(px(300.), px(3000.)), body);
        assert!(3000. * tall <= 600. - FIT_PADDING * 2. + 0.01);
        assert_eq!(
            fit_zoom(size(px(50.), px(20.)), body),
            FIT_MAX,
            "小さな図は膨らませすぎない"
        );
    }

    #[test]
    fn offset_keeps_the_diagram_in_view() {
        let body = size(px(400.), px(300.));
        // 枠より小さい向きは真ん中。
        let centered = clamp_offset(point(px(-999.), px(999.)), size(px(200.), px(100.)), body);
        assert_eq!(centered, point(px(100.), px(100.)));
        // 大きい向きは端が枠の内側へ入らない。
        let image = size(px(800.), px(600.));
        assert_eq!(
            clamp_offset(point(px(50.), px(-900.)), image, body),
            point(px(0.), px(-300.))
        );
        assert_eq!(
            clamp_offset(point(px(-100.), px(-100.)), image, body),
            point(px(-100.), px(-100.))
        );
    }
}
