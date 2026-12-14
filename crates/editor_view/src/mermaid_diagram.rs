//! Markdown プレビューの mermaid コードブロックを図にする（D05 / O29）。
//!
//! 図は純 Rust の `mermaid-rs-renderer`（MIT）で SVG にし、GPUI の SVG 描画（resvg・2 倍で
//! ラスタライズ）で画像にする。ブラウザも Node も使わない。
//!
//! 描いた画像は [`MermaidDiagrams`] が「ソース文字列 → 画像 / エラー」で持ち、本文が変わっても
//! 同じソースの図は描き直さない（ライブプレビューで打鍵のたびに全図を作り直さない）。
//! 画像は同期で作ってから `ImageSource::Render` で渡す＝非同期の読み込み待ちが無く、
//! 描き直しの間に空白が挟まる（ちらつく）ことがない。使われなくなった画像は GPU の atlas から外す。

use std::collections::HashMap;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::Arc;

use gpui::{App, RenderImage, SharedString, Window};
use theme_core::{hex_string, Appearance, Theme};

/// コードブロックの言語名が mermaid か（`mermaid` / `Mermaid {..}` など頭の語で見る）。
pub(crate) fn is_mermaid(lang: Option<&str>) -> bool {
    lang.and_then(|lang| lang.split_whitespace().next())
        .is_some_and(|word| word.eq_ignore_ascii_case("mermaid"))
}

/// 1 つの図の結果。
#[derive(Clone)]
pub(crate) enum Diagram {
    Rendered(Arc<RenderImage>),
    /// 構文エラーなど（プレビューは元のコードとこの文を出す）。
    Failed(SharedString),
}

/// 図のキャッシュ（EditorView が持つ）。色はテーマから作るので、テーマが変われば全部描き直す。
#[derive(Default)]
pub(crate) struct MermaidDiagrams {
    /// 今の図を描いた配色（テーマの色トークンから作った指紋）。
    palette: String,
    entries: HashMap<String, Diagram>,
}

impl MermaidDiagrams {
    pub(crate) fn get(&self, source: &str) -> Option<&Diagram> {
        self.entries.get(source)
    }

    /// `blocks` の mermaid ブロックを全部描ける状態にする。新しいソースだけ描き、本文から消えた
    /// ソースの画像は捨てる（atlas からも外す）。描き直しは変わったブロックだけ。
    pub(crate) fn sync(
        &mut self,
        blocks: &[markdown::Block],
        theme: &Theme,
        window: &mut Window,
        cx: &mut App,
    ) {
        let palette = palette_key(theme);
        if palette != self.palette {
            self.palette = palette;
            for (_, diagram) in self.entries.drain() {
                release(diagram, window, cx);
            }
        }
        let sources: Vec<&str> = blocks
            .iter()
            .filter_map(|block| match block {
                markdown::Block::Code { lang, text } if is_mermaid(lang.as_deref()) => {
                    Some(text.as_str())
                }
                _ => None,
            })
            .collect();
        let stale: Vec<String> = self
            .entries
            .keys()
            .filter(|source| !sources.contains(&source.as_str()))
            .cloned()
            .collect();
        for source in stale {
            if let Some(diagram) = self.entries.remove(&source) {
                release(diagram, window, cx);
            }
        }
        for source in sources {
            if self.entries.contains_key(source) {
                continue;
            }
            let diagram = match render_svg(source, theme) {
                Ok(svg) => match cx.svg_renderer().render_single_frame(svg.as_bytes(), 1.0) {
                    Ok(image) => Diagram::Rendered(image),
                    Err(error) => Diagram::Failed(error.to_string().into()),
                },
                Err(error) => Diagram::Failed(error.into()),
            };
            self.entries.insert(source.to_string(), diagram);
        }
    }
}

fn release(diagram: Diagram, window: &mut Window, cx: &mut App) {
    if let Diagram::Rendered(image) = diagram {
        cx.drop_image(image, Some(window));
    }
}

/// mermaid のソースを SVG にする。構文エラーは文で返す。描画側の想定外の入力で panic しても
/// エディタごと落とさず、エラーとして返す（書きかけのソースはライブプレビューで常に来る）。
///
/// 事前の検査（`validator`）は閉じていない `subgraph`・行頭の矢印・壊れた `%%{init}%%` などを
/// 行番号付きで捕まえるので使うが、「宣言していない参加者」だけは無視する（Mermaid 本家は
/// sequence の参加者を暗黙に作る＝正しい図を誤ってエラーにしてしまうため。この検査は最後に走るので
/// 無視しても他の検査は飛ばない）。
pub(crate) fn render_svg(source: &str, theme: &Theme) -> Result<String, String> {
    let palette = mermaid_theme(theme);
    let layout = mermaid_rs_renderer::LayoutConfig::default();
    let rendered = catch_unwind(AssertUnwindSafe(|| {
        match mermaid_rs_renderer::validator::validate(source) {
            Ok(()) | Err(mermaid_rs_renderer::ParseError::UnknownParticipant { .. }) => {}
            Err(error) => return Err(error.to_string()),
        }
        let parsed =
            mermaid_rs_renderer::parse_mermaid(source).map_err(|error| error.to_string())?;
        let positioned = mermaid_rs_renderer::compute_layout(&parsed.graph, &palette, &layout);
        Ok(mermaid_rs_renderer::render_svg(
            &positioned,
            &palette,
            &layout,
        ))
    }));
    rendered.unwrap_or_else(|_| Err(i18n::t!("editor.mermaid_crashed").to_string()))
}

/// テーマの色トークンから図の配色を作る。土台は Mermaid の dark / modern（ブランチ・円グラフの
/// 識別色はそのまま使う）で、面・文字・罫線は necoder のトークンに寄せる（プレビューの中で
/// 図だけ浮かない・ダーク / ライトのどちらでも文字が読める）。
fn mermaid_theme(theme: &Theme) -> mermaid_rs_renderer::Theme {
    let mut palette = match theme.appearance {
        Appearance::Dark => mermaid_rs_renderer::Theme::dark(),
        Appearance::Light => mermaid_rs_renderer::Theme::modern(),
    };
    let (bg2, bg3) = (hex_string(theme.bg2), hex_string(theme.bg3));
    let (fg0, fg1, fg2) = (
        hex_string(theme.fg0),
        hex_string(theme.fg1),
        hex_string(theme.fg2),
    );
    let border = hex_string(theme.border);
    palette.background = bg2.clone();
    palette.primary_color = bg3.clone();
    palette.primary_text_color = fg0.clone();
    palette.primary_border_color = fg2.clone();
    palette.line_color = fg1.clone();
    palette.text_color = fg0.clone();
    palette.edge_label_background = bg2.clone();
    palette.cluster_background = hex_string(theme.bg1);
    palette.cluster_border = border.clone();
    palette.sequence_actor_fill = bg3.clone();
    palette.sequence_actor_border = fg2.clone();
    palette.sequence_actor_line = fg2.clone();
    palette.sequence_note_fill = bg3.clone();
    palette.sequence_note_border = border;
    palette.sequence_activation_fill = bg3;
    palette.sequence_activation_border = fg2;
    palette.git_commit_label_color = fg0.clone();
    palette.git_commit_label_background = bg2;
    palette.git_tag_label_color = fg0.clone();
    palette.pie_title_text_color = fg0.clone();
    palette.pie_section_text_color = fg0.clone();
    palette.pie_legend_text_color = fg0;
    palette.pie_stroke_color = fg1;
    palette
}

/// 配色が変わったかを見る指紋（図に使うトークンだけ）。
pub(crate) fn palette_key(theme: &Theme) -> String {
    [
        theme.bg1,
        theme.bg2,
        theme.bg3,
        theme.fg0,
        theme.fg1,
        theme.fg2,
        theme.border,
    ]
    .into_iter()
    .map(hex_string)
    .collect::<Vec<_>>()
    .join(",")
        + match theme.appearance {
            Appearance::Dark => ",dark",
            Appearance::Light => ",light",
        }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FLOWCHART: &str =
        "flowchart LR\n    A[Start] --> B{OK?}\n    B -->|Yes| C[Done]\n    B -->|No| A\n";
    const SEQUENCE: &str = "sequenceDiagram\n    Alice->>Bob: Hello\n    Bob-->>Alice: Hi\n";
    const GIT_GRAPH: &str =
        "gitGraph\n    commit\n    branch feature\n    checkout feature\n    commit\n    checkout main\n    merge feature\n";

    #[test]
    fn recognizes_mermaid_fence() {
        assert!(is_mermaid(Some("mermaid")));
        assert!(is_mermaid(Some("Mermaid {theme: dark}")));
        assert!(!is_mermaid(Some("rust")));
        assert!(!is_mermaid(Some("mermaidx")));
        assert!(!is_mermaid(None));
    }

    #[test]
    fn renders_representative_diagrams_in_both_themes() {
        for theme in [Theme::dark(), Theme::light()] {
            for source in [FLOWCHART, SEQUENCE, GIT_GRAPH] {
                let svg = render_svg(source, &theme).expect("代表例は描ける");
                assert!(svg.contains("<svg"), "{source}");
                // 文字はテーマの主文字色で描く（ダーク / ライトのどちらでも読める）。
                assert!(svg.contains(&hex_string(theme.fg0)), "{source}");
            }
        }
    }

    #[test]
    fn syntax_error_is_reported_not_panicked() {
        let error = render_svg("flowchart LR\n    A --> \n    ]]]", &Theme::dark());
        assert!(error.is_err());
        let error = render_svg("notADiagram\n  foo", &Theme::dark());
        assert!(error.is_err());
    }

    #[test]
    fn palette_follows_appearance() {
        assert_ne!(palette_key(&Theme::dark()), palette_key(&Theme::light()));
    }
}
