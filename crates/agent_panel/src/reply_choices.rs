//! reply_choices — **担当の返事の「推奨」と「選択肢」にクリックで答える**（UI-SPEC §6「返事への答え」）。
//!
//! 担当が返事に推奨（`推奨: B` など）や選択肢（`A. …` / `B. …`）を書いて止まった時、人が文を打たずに
//! 意思表示できるようにする。見分け方は**文面の決まった書き方を読む**（エージェントに書式を強いない＝
//! どの ACP エージェントの返事にも効き、普段の書き方のまま拾える）。
//!
//! - 読むのは Markdown を解いた後のブロック（`markdown::parse`）。コードブロックと表の中は読まない
//! - 推奨 = 行の頭が `推奨` / `おすすめ` / `Recommendation` などの語 + 区切り（`:` `：` `は` など）。
//!   見出しが語だけ（`## 推奨`）なら次のブロックの 1 行目を中身にする
//! - 選択肢 = 行の頭が `A.` `A)` `A:` `(A)` `A案` `案A` `Option A` など。**A（または 1）から始まって
//!   1 つずつ進む 2 つ以上の並び**だけを選択肢と見なす（文中の `A:` 1 つでは出さない）。
//!   素の番号付きリスト（`1.` `2.`）は手順にも使うので選択肢にしない（`案1` `Option 1` は選択肢）
//! - 出すのは**会話の最後の返事**だけ（その後に人の発話が無く、スレッドが人の手番で止まっている時）。
//!   古い返事のボタンを押して食い違った返事を送らないように
//! - 押した結果は人の発話として送る（[`AgentPanel::send_user_prompt_to`]・transcript に User として残る）

use super::*;

/// 選択肢 1 つ。`label` は記号（`A` / `1`）、`title` は記号の後の見出し（1 行目）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ReplyChoice {
    pub label: String,
    pub title: String,
    /// 返事の何番目のブロックか。
    pub block: usize,
    /// 段落の途中の行なら、その行の頭（ブロックのテキスト内の byte 位置）。見出し・リスト項目は `None`。
    pub line_start: Option<usize>,
}

/// 返事から読んだ推奨と選択肢。どちらも無ければ今までどおりに描く。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct ReplyPrompts {
    /// 推奨の行（語を含めた 1 行・長ければ畳む）。
    pub recommendation: Option<String>,
    pub choices: Vec<ReplyChoice>,
}

impl ReplyPrompts {
    pub fn is_empty(&self) -> bool {
        self.recommendation.is_none() && self.choices.is_empty()
    }
}

/// 推奨の行・選択肢の見出しを送る文に載せる時の長さの上限（文字数）。
const QUOTE_MAX_CHARS: usize = 160;

/// 推奨の語（行の頭）。英語は大文字小文字を見ない。
const RECOMMEND_WORDS: &[&str] = &[
    "推奨",
    "おすすめ",
    "オススメ",
    "お勧め",
    "お薦め",
    "my recommendation",
    "recommendation",
    "recommended",
    "i recommend",
];

/// 選択肢の前置きの語（`案A` / `Option A` / `選択肢 1`）。
const CHOICE_WORDS: &[&str] = &["選択肢", "案", "option", "plan", "choice"];

/// 選択肢の候補が書かれた場所の種類。並びは同じ種類の中だけで作る（リストの後の段落の `C:` を続きにしない）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CandidateKind {
    ListItem { depth: usize },
    Heading { level: u8 },
    Paragraph,
}

/// 選択肢の候補（記号つきの行）と、並びが続いているかを決めるための位置。
struct Candidate {
    choice: ReplyChoice,
    kind: CandidateKind,
    /// 段落の何行目か（見出し・リスト項目は 0）。
    line_index: usize,
    /// 段落の最後の行か（見出し・リスト項目は true）。
    last_line: bool,
}

/// 返事のブロック列から推奨と選択肢を読む。
pub(crate) fn analyze(blocks: &[markdown::Block]) -> ReplyPrompts {
    let mut recommendation = None;
    // 選択肢の候補（記号つきの行）。後で「A から 1 つずつ進む、隣り合った並び」だけを残す。
    let mut candidates: Vec<Candidate> = Vec::new();
    // 次のブロックの 1 行目（推奨の語だけの行の中身）。語だけの行に出会った時だけ引く。
    // 次のブロックが別の節の見出しなら中身にしない（`## 推奨` の直後の `## 未解決の問題` を推奨にしない）。
    // 別の節 = 語の見出しと同じか上の段の見出し。語が見出しでない（段落・リスト）なら、どの見出しも別の節。
    let next_block_line = |block_index: usize, own_level: Option<u8>| {
        let next = blocks.get(block_index + 1)?;
        if let markdown::Block::Heading { level, .. } = next {
            if own_level.is_none_or(|own_level| *level <= own_level) {
                return None;
            }
        }
        block_first_line(next)
    };
    for (block_index, block) in blocks.iter().enumerate() {
        match block {
            markdown::Block::Heading { text, .. } | markdown::Block::ListItem { text, .. } => {
                let line = first_line(text);
                if recommendation.is_none() {
                    let own_level = match block {
                        markdown::Block::Heading { level, .. } => Some(*level),
                        _ => None,
                    };
                    recommendation =
                        recommendation_line(line, || next_block_line(block_index, own_level));
                }
                if let Some((label, title)) = choice_label(line) {
                    let kind = match block {
                        markdown::Block::Heading { level, .. } => {
                            CandidateKind::Heading { level: *level }
                        }
                        markdown::Block::ListItem { depth, .. } => {
                            CandidateKind::ListItem { depth: *depth }
                        }
                        _ => CandidateKind::Paragraph,
                    };
                    candidates.push(Candidate {
                        choice: ReplyChoice {
                            label,
                            title,
                            block: block_index,
                            line_start: None,
                        },
                        kind,
                        line_index: 0,
                        last_line: true,
                    });
                }
            }
            markdown::Block::Paragraph { text, .. } => {
                let lines: Vec<&str> = text.split('\n').collect();
                let mut offset = 0;
                for (line_index, line) in lines.iter().enumerate() {
                    if recommendation.is_none() {
                        // 段落の途中の行が語だけなら、次の行を中身にする（最後の行なら次のブロック）。
                        recommendation =
                            recommendation_line(line, || match lines.get(line_index + 1) {
                                Some(next) => Some(next.trim()).filter(|next| !next.is_empty()),
                                None => next_block_line(block_index, None),
                            });
                    }
                    if let Some((label, title)) = choice_label(line) {
                        candidates.push(Candidate {
                            choice: ReplyChoice {
                                label,
                                title,
                                block: block_index,
                                // 段落の頭の行はブロック全体として扱う（分けて描く必要が無い）。
                                line_start: (line_index > 0).then_some(offset),
                            },
                            kind: CandidateKind::Paragraph,
                            line_index,
                            last_line: line_index + 1 == lines.len(),
                        });
                    }
                    offset += line.len() + 1;
                }
            }
            _ => {}
        }
    }
    ReplyPrompts {
        recommendation,
        choices: choice_run(blocks, candidates),
    }
}

/// ブロックの 1 行目（推奨の中身に使う。コードや表は使わない）。
fn block_first_line(block: &markdown::Block) -> Option<&str> {
    match block {
        markdown::Block::Paragraph { text, .. }
        | markdown::Block::ListItem { text, .. }
        | markdown::Block::Heading { text, .. } => {
            Some(first_line(text).trim()).filter(|line| !line.is_empty())
        }
        _ => None,
    }
}

/// `next` が `previous` のすぐ続きに書かれているか（同じ並びに入れてよいか）。
/// - リスト項目: 同じ深さで、間にあるのはより深いリスト項目（選択肢の説明の小項目）だけ
/// - 見出し: 同じ大きさで、間に同じか上の段の見出し（別の節）が無い（本文は挟んでよい）
/// - 段落: 同じ段落の次の行か、段落の最後の行のすぐ次のブロックの頭の行（空行で区切った `(A)` `(B)`）
fn adjacent(blocks: &[markdown::Block], previous: &Candidate, next: &Candidate) -> bool {
    if previous.kind != next.kind {
        return false;
    }
    let between = blocks
        .get(previous.choice.block + 1..next.choice.block)
        .unwrap_or_default();
    match next.kind {
        CandidateKind::ListItem { depth } => between.iter().all(|block| {
            matches!(block, markdown::Block::ListItem { depth: inner, .. } if *inner > depth)
        }),
        CandidateKind::Heading { level } => between.iter().all(|block| {
            !matches!(block, markdown::Block::Heading { level: inner, .. } if *inner <= level)
        }),
        CandidateKind::Paragraph => {
            if previous.choice.block == next.choice.block {
                next.line_index == previous.line_index + 1
            } else {
                next.choice.block == previous.choice.block + 1
                    && previous.last_line
                    && next.line_index == 0
            }
        }
    }
}

/// `candidate` が `parent`（並びの最後の選択肢）の配下にあるか。深さ（段）だけでなく、間のブロックも
/// 配下に収まっているかを見る（別の節に入った後の入れ子の選択肢を、前の節の選択肢の説明と見なさない）。
/// - リスト項目: より深く、間は全部 `parent` より深いリスト項目
/// - 見出し: より下の段の見出しか、本文（段落・リスト）の候補で、間に `parent` と同じか上の段の見出し
///   （別の節）が無い（`### 案A` の下の本文の `A: 変更箇所は一つです` は案A の説明）
fn nested_under(blocks: &[markdown::Block], parent: &Candidate, candidate: &Candidate) -> bool {
    let between = blocks
        .get(parent.choice.block + 1..candidate.choice.block)
        .unwrap_or_default();
    match (parent.kind, candidate.kind) {
        (CandidateKind::ListItem { depth: parent_depth }, CandidateKind::ListItem { depth }) => {
            depth > parent_depth
                && between.iter().all(|block| {
                    matches!(block, markdown::Block::ListItem { depth: inner, .. } if *inner > parent_depth)
                })
        }
        (CandidateKind::Heading { level: parent_level }, kind) => {
            let deeper = match kind {
                CandidateKind::Heading { level } => level > parent_level,
                CandidateKind::ListItem { .. } | CandidateKind::Paragraph => true,
            };
            deeper
                && !between.iter().any(|block| {
                    matches!(block, markdown::Block::Heading { level: inner, .. } if *inner <= parent_level)
                })
        }
        _ => false,
    }
}

/// 候補から、`A`（または `1`）で始まり 1 つずつ進む、隣り合った最初の並び（2 つ以上）を取り出す。
fn choice_run(blocks: &[markdown::Block], candidates: Vec<Candidate>) -> Vec<ReplyChoice> {
    let mut run: Vec<Candidate> = Vec::new();
    for candidate in candidates {
        // 並びの最後の選択肢の配下にある、より深い候補は選択肢の説明（`- A. 一` の下の `  - A. 補足`・
        // `### 案A` の下の `#### B: 補足`）。記号で始まっても並びを壊さずに飛ばす。
        let nested_in_run = run
            .last()
            .is_some_and(|last| nested_under(blocks, last, &candidate));
        if nested_in_run {
            continue;
        }
        let extends = run.last().is_some_and(|last| {
            next_label(&last.choice.label).as_deref() == Some(&candidate.choice.label)
                && adjacent(blocks, last, &candidate)
        });
        if extends {
            run.push(candidate);
        } else if run.len() >= 2 {
            // 並びが閉じた後の記号（一覧の後の本文の `C:`・別の節の `B:` など）は見ない。
            break;
        } else if candidate.choice.label == "A" || candidate.choice.label == "1" {
            run = vec![candidate];
        } else {
            run.clear();
        }
    }
    if run.len() >= 2 {
        run.into_iter().map(|candidate| candidate.choice).collect()
    } else {
        Vec::new()
    }
}

/// `A` → `B`・`1` → `2`。
fn next_label(label: &str) -> Option<String> {
    if let Ok(number) = label.parse::<u32>() {
        return Some((number + 1).to_string());
    }
    let mut chars = label.chars();
    let letter = chars.next()?;
    if chars.next().is_some() || !letter.is_ascii_uppercase() || letter == 'Z' {
        return None;
    }
    char::from_u32(letter as u32 + 1).map(String::from)
}

/// 行の頭が語か（英語は大文字小文字を見ない・日本語はそのまま比べる）。
fn starts_with_word(line: &str, word: &str) -> bool {
    line.get(..word.len())
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case(word))
}

fn first_line(text: &str) -> &str {
    text.split('\n').next().unwrap_or_default()
}

/// 行の頭が推奨の語なら、推奨の行（語を含む）を返す。語だけの行は `next_line`（次の行）を中身にする。
/// `next_line` は語だけの行の時にしか呼ばない（推奨の無い長い段落で、行ごとに残りを読まない）。
fn recommendation_line<'a>(
    line: &str,
    next_line: impl FnOnce() -> Option<&'a str>,
) -> Option<String> {
    // 頭の記号（`→` `✅` `💡` `>` など）は飛ばす。
    let line = line
        .trim_start_matches(|character: char| !character.is_alphanumeric())
        .trim_end();
    let word = RECOMMEND_WORDS
        .iter()
        .find(|word| starts_with_word(line, word))?;
    let rest = &line[word.len()..];
    let follows = rest.chars().next();
    let delimited = match follows {
        None => true,
        Some(character) => {
            matches!(
                character,
                ':' | '：' | 'は' | '案' | '（' | '(' | '→' | '—' | '-'
            ) || character.is_whitespace()
        }
    };
    if !delimited {
        return None;
    }
    let content = rest.trim_start_matches(|character: char| {
        matches!(character, ':' | '：' | 'は' | '→' | '—' | '-') || character.is_whitespace()
    });
    // `推奨はありません` `推奨: なし` `Recommendation: none` は推奨が無いと言っている（承認させない）。
    if says_none(
        content
            .trim_start_matches('案')
            .trim_start_matches(|character: char| {
                matches!(character, ':' | '：' | 'は' | '→' | '—' | '-')
                    || character.is_whitespace()
            }),
    ) {
        return None;
    }
    if content.is_empty() || content == "案" {
        let body = next_line()?;
        if says_none(body) {
            return None;
        }
        return Some(clip(&format!(
            "{}: {body}",
            line.trim_end_matches([':', '：'])
        )));
    }
    Some(clip(line))
}

/// 推奨の中身が「無い」と言っているか（`ありません` `なし` `特にありません` `none` `N/A` など）。
fn says_none(content: &str) -> bool {
    const NONE_WORDS: &[&str] = &[
        "ありません",
        "ないです",
        "ない",
        "無い",
        "なし",
        "無し",
        "特にありません",
        "特にない",
        "特に無い",
        "特になし",
        "特に無し",
        "none",
        "n/a",
        "no recommendation",
        "nothing",
    ];
    let content = content
        .trim_start_matches(|character: char| !character.is_alphanumeric() && character != '/');
    NONE_WORDS
        .iter()
        .any(|word| starts_with_word(content, word))
}

/// 行の頭の選択肢の記号を読む。`(記号, 見出し)`。
fn choice_label(line: &str) -> Option<(String, String)> {
    let line = line.trim();
    // `案A` / `Option A` / `選択肢 1`（語が前置き。記号の後の区切りは無くてもよい）。
    for word in CHOICE_WORDS {
        if starts_with_word(line, word) {
            let rest = line[word.len()..].trim_start();
            if let Some((label, rest)) = take_label(rest, true) {
                if rest.chars().next().is_some_and(char::is_alphanumeric) {
                    continue;
                }
                return Some((label, title(rest)));
            }
        }
    }
    // `(A)` / `（A）`
    if let Some(rest) = line.strip_prefix('(').or_else(|| line.strip_prefix('（')) {
        let (label, rest) = take_label(rest, false)?;
        let rest = rest.strip_prefix(')').or_else(|| rest.strip_prefix('）'))?;
        return Some((label, title(rest)));
    }
    let (label, rest) = take_label(line, false)?;
    // `A案`
    if let Some(rest) = rest.strip_prefix('案') {
        return Some((label, title(rest)));
    }
    // `A.` `A)` `A:` `A：` `A．` `A、` `A）` の後は空白か行末（`A.B` や `A:B` は記号と読まない）。
    let mut chars = rest.chars();
    let delimiter = chars.next()?;
    if matches!(delimiter, '：' | '．' | '、' | '）') {
        return Some((label, title(chars.as_str())));
    }
    if matches!(delimiter, '.' | ')' | ':') {
        let after = chars.as_str();
        if after.is_empty() || after.starts_with(char::is_whitespace) {
            return Some((label, title(after)));
        }
        return None;
    }
    // `A — 見出し` / `A - 見出し`
    if delimiter.is_whitespace() {
        let after = chars.as_str().trim_start();
        let mut after_chars = after.chars();
        if matches!(after_chars.next(), Some('—' | '–' | '-'))
            && after_chars.as_str().starts_with(char::is_whitespace)
        {
            return Some((label, title(after_chars.as_str())));
        }
    }
    None
}

/// 頭の記号 1 つ（`A`〜`Z`・全角 `Ａ`〜`Ｚ` は半角に）。`digits` なら `1`〜`99` も。
fn take_label(text: &str, digits: bool) -> Option<(String, &str)> {
    let mut chars = text.char_indices();
    let (_, first) = chars.next()?;
    let letter = match first {
        'A'..='Z' => Some(first),
        'Ａ'..='Ｚ' => char::from_u32(first as u32 - 'Ａ' as u32 + 'A' as u32),
        _ => None,
    };
    if let Some(letter) = letter {
        let rest = &text[first.len_utf8()..];
        // `API` `Add` の頭の文字は記号ではない。
        if rest.starts_with(|character: char| character.is_ascii_alphanumeric()) {
            return None;
        }
        return Some((letter.to_string(), rest));
    }
    if digits && first.is_ascii_digit() && first != '0' {
        let end = text
            .char_indices()
            .find(|(_, character)| !character.is_ascii_digit())
            .map_or(text.len(), |(index, _)| index);
        if end > 2 {
            return None;
        }
        return Some((text[..end].to_string(), &text[end..]));
    }
    None
}

/// 記号の後の見出し（頭の区切りと空白を落とした 1 行目・長ければ畳む）。
fn title(rest: &str) -> String {
    clip(
        rest.trim_start_matches(|character: char| {
            matches!(
                character,
                ':' | '：' | '.' | '．' | ')' | '）' | '—' | '–' | '-' | '、'
            ) || character.is_whitespace()
        })
        .trim_end(),
    )
}

fn clip(text: &str) -> String {
    if text.chars().count() <= QUOTE_MAX_CHARS {
        return text.to_string();
    }
    let mut clipped: String = text.chars().take(QUOTE_MAX_CHARS).collect();
    clipped.push('…');
    clipped
}

/// 選んだ選択肢の並び（送る文の中身）。1 行 1 つの `- A: 見出し`（見出しが無ければ記号だけ）。
pub(crate) fn choices_lines<'a>(choices: impl IntoIterator<Item = &'a ReplyChoice>) -> String {
    choices
        .into_iter()
        .map(|choice| {
            if choice.title.is_empty() {
                format!("- {}", choice.label)
            } else {
                format!("- {}: {}", choice.label, choice.title)
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// 「推奨を承認」で送る文。
pub(crate) fn recommendation_message(recommendation: &str) -> String {
    i18n::t!("agent.reply_recommend_message", "recommendation" => recommendation).to_string()
}

/// 「承認」で送る文（選んだ選択肢を並べる）。
pub(crate) fn choices_message<'a>(choices: impl IntoIterator<Item = &'a ReplyChoice>) -> String {
    i18n::t!("agent.reply_choices_message", "choices" => choices_lines(choices)).to_string()
}

/// 押した答え。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ReplyAnswer {
    Recommendation,
    Choices,
}

impl AgentPanel {
    /// 推奨・選択肢のボタンを出す返事（表示中のスレッドの Entry の番号）。会話の最後の返事で、その後に
    /// 人の発話が無く、スレッドが人の手番で止まっている時だけ。推奨も選択肢も無い返事でも番号は返す
    /// （描く側が [`Self::reply_prompts_at`] で中身を見る）。
    pub(crate) fn reply_prompt_entry(&self) -> Option<usize> {
        if self.chat_mode {
            return None;
        }
        let thread = self.threads.get(self.active)?;
        if !matches!(
            thread.activity(),
            ThreadActivity::Idle | ThreadActivity::Done { .. }
        ) {
            return None;
        }
        let last_agent = thread
            .entries
            .iter()
            .rposition(|entry| matches!(entry, Entry::Agent(_)))?;
        let answered = thread.entries[last_agent + 1..]
            .iter()
            .any(|entry| matches!(entry, Entry::User(_) | Entry::AutoPrompt(_)));
        (!answered).then_some(last_agent)
    }

    /// `entry_index` の返事から読んだ推奨と選択肢（ボタンを出す返事でなければ / 何も無ければ `None`）。
    pub(crate) fn reply_prompts_at(&self, entry_index: usize) -> Option<ReplyPrompts> {
        if self.reply_prompt_entry() != Some(entry_index) {
            return None;
        }
        let thread = self.threads.get(self.active)?;
        let Some(Entry::Agent(text)) = thread.entries.get(entry_index) else {
            return None;
        };
        let blocks = self.markdown_cache.borrow_mut().parse(text);
        // 1 フレームで同じ返事を何度も引く（高さの判定・本文・ボタン）。解いたブロック列が同じ
        // （`MarkdownBlockCache` が同じ `Arc` を返す）間は前の読み取りを使う。
        let mut cache = self.reply_prompts_cache.borrow_mut();
        let prompts = match cache.as_ref() {
            Some((cached_blocks, prompts)) if Arc::ptr_eq(cached_blocks, &blocks) => {
                prompts.clone()
            }
            _ => {
                let prompts = analyze(&blocks);
                *cache = Some((blocks, prompts.clone()));
                prompts
            }
        };
        Some(prompts).filter(|prompts| !prompts.is_empty())
    }

    /// いまの高さを決めている「ボタンを出す返事」（スレッド id と Entry の番号）。変わったら測り直す。
    pub(crate) fn reply_prompt_layout(&self) -> Option<(String, usize)> {
        let entry_index = self.reply_prompt_entry()?;
        self.reply_prompts_at(entry_index)?;
        let thread = self.threads.get(self.active)?;
        Some((thread.id.clone(), entry_index))
    }

    /// 表示中のスレッドの id（無ければ空＝どのスレッドとも一致しない）。
    fn shown_thread_id(&self) -> String {
        self.threads
            .get(self.active)
            .map(|thread| thread.id.clone())
            .unwrap_or_default()
    }

    fn reply_picks_key(&self, entry_index: usize) -> Option<(String, usize)> {
        let thread = self.threads.get(self.active)?;
        Some((thread.id.clone(), entry_index))
    }

    /// 選んでいる選択肢（`choices` の番号）。
    pub(crate) fn reply_picks(&self, entry_index: usize) -> BTreeSet<usize> {
        self.reply_picks_key(entry_index)
            .and_then(|key| self.reply_choice_picks.get(&key).cloned())
            .unwrap_or_default()
    }

    /// いま表示中のスレッドが `thread_id` か（押したボタンを描いた時のスレッドのままか）。
    /// GPUI のマウスイベントは前に描いたフレームのリスナーで処理されるので、スレッドを切り替えた直後の
    /// クリックが、切り替え先の同じ番号の返事に効かないように確かめる。
    fn shows_thread(&self, thread_id: &str) -> bool {
        self.threads
            .get(self.active)
            .is_some_and(|thread| thread.id == thread_id)
    }

    /// 選択肢のチェックを切り替える。`thread_id` = チェックボックスを描いた時のスレッド（違えば何もしない）。
    pub(crate) fn toggle_reply_choice(
        &mut self,
        thread_id: &str,
        entry_index: usize,
        choice_index: usize,
        cx: &mut Context<Self>,
    ) -> bool {
        if !self.shows_thread(thread_id) || self.reply_prompts_at(entry_index).is_none() {
            return false;
        }
        let Some(key) = self.reply_picks_key(entry_index) else {
            return false;
        };
        let picks = self.reply_choice_picks.entry(key).or_default();
        if !picks.remove(&choice_index) {
            picks.insert(choice_index);
        }
        cx.notify();
        true
    }

    /// 答えをスレッドへ送る（人の発話）。`thread_id` = ボタンを描いた時のスレッド。押した時に表示中の
    /// スレッドが違う・返事がもう最後でない・選んでいない時は何もしない。
    pub(crate) fn answer_reply(
        &mut self,
        thread_id: &str,
        entry_index: usize,
        answer: ReplyAnswer,
        cx: &mut Context<Self>,
    ) -> bool {
        if !self.shows_thread(thread_id) {
            return false;
        }
        let Some(prompts) = self.reply_prompts_at(entry_index) else {
            return false;
        };
        let message = match answer {
            ReplyAnswer::Recommendation => {
                let Some(recommendation) = prompts.recommendation.as_deref() else {
                    return false;
                };
                recommendation_message(recommendation)
            }
            ReplyAnswer::Choices => {
                let picks = self.reply_picks(entry_index);
                let chosen: Vec<&ReplyChoice> = picks
                    .iter()
                    .filter_map(|index| prompts.choices.get(*index))
                    .collect();
                if chosen.is_empty() {
                    return false;
                }
                choices_message(chosen)
            }
        };
        if let Some(key) = self.reply_picks_key(entry_index) {
            self.reply_choice_picks.remove(&key);
        }
        self.send_user_prompt_to(self.active, message, cx)
    }

    /// 開発用: 表示中の会話の最後の返事の `choice_index` 番目の選択肢を切り替える（offscreen 撮影用）。
    #[cfg(debug_assertions)]
    pub fn debug_toggle_reply_choice(&mut self, choice_index: usize, cx: &mut Context<Self>) {
        let Some(thread_id) = self
            .threads
            .get(self.active)
            .map(|thread| thread.id.clone())
        else {
            return;
        };
        if let Some(entry_index) = self.reply_prompt_entry() {
            self.toggle_reply_choice(&thread_id, entry_index, choice_index, cx);
        }
    }

    /// 選択肢のチェックボックス（16px の箱・選んだ物はスレッド色の ☑）。
    fn render_reply_checkbox(
        &self,
        entry_index: usize,
        choice_index: usize,
        checked: bool,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let theme = &self.theme;
        let color = self.active_color();
        let hover = theme.fg0;
        let thread_id = self.shown_thread_id();
        div()
            .id(("reply-choice", choice_index))
            .debug_selector(move || format!("reply-choice-{choice_index}"))
            .flex_none()
            .w(px(16.))
            .flex()
            .justify_center()
            .cursor_pointer()
            .text_color(if checked { color } else { theme.fg2 })
            .hover(move |style| style.text_color(if checked { color } else { hover }))
            .child(if checked { "☑" } else { "☐" })
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, _, _window, cx| {
                    cx.stop_propagation();
                    this.toggle_reply_choice(&thread_id, entry_index, choice_index, cx);
                }),
            )
            .into_any_element()
    }

    /// 選択肢を含むブロックを描く（含まなければ `None`＝普段の描き方）。リスト項目は点の代わりに、
    /// 見出しは頭にチェックボックスを置く。段落は選択肢の行の頭で分けて、各選択肢の行に置く。
    pub(crate) fn render_reply_choice_block(
        &self,
        entry_index: usize,
        block_index: usize,
        block: &markdown::Block,
        prompts: Option<&ReplyPrompts>,
        cx: &mut Context<Self>,
    ) -> Option<gpui::AnyElement> {
        let prompts = prompts?;
        let anchors: Vec<(usize, &ReplyChoice)> = prompts
            .choices
            .iter()
            .enumerate()
            .filter(|(_, choice)| choice.block == block_index)
            .collect();
        if anchors.is_empty() {
            return None;
        }
        let picks = self.reply_picks(entry_index);
        let theme = &self.theme;
        match block {
            markdown::Block::ListItem {
                depth, text, spans, ..
            } => {
                let (choice_index, _) = anchors[0];
                Some(
                    div()
                        .flex()
                        .gap(px(7.))
                        .pl(px(2.0 + *depth as f32 * 16.0))
                        .child(self.render_reply_checkbox(
                            entry_index,
                            choice_index,
                            picks.contains(&choice_index),
                            cx,
                        ))
                        .child(div().flex_1().min_w_0().child(self.push_markdown_text(
                            text.clone(),
                            spans,
                            cx,
                        )))
                        .into_any_element(),
                )
            }
            markdown::Block::Heading { level, text, spans } => {
                let (choice_index, _) = anchors[0];
                let size = self.transcript_font_sizes.1 + heading_size_step(*level);
                Some(
                    div()
                        .pt(px(2.))
                        .flex()
                        .items_center()
                        .gap(px(7.))
                        .text_size(px(size))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(theme.fg0)
                        .child(self.render_reply_checkbox(
                            entry_index,
                            choice_index,
                            picks.contains(&choice_index),
                            cx,
                        ))
                        .child(div().flex_1().min_w_0().child(self.push_markdown_text(
                            text.clone(),
                            spans,
                            cx,
                        )))
                        .into_any_element(),
                )
            }
            markdown::Block::Paragraph { text, spans } => {
                // 区切り = 選択肢の行の頭（段落の頭の行は 0）。各区切りから次の区切りまでが 1 片。
                let mut cuts: Vec<(usize, Option<usize>)> = anchors
                    .iter()
                    .map(|(choice_index, choice)| {
                        (choice.line_start.unwrap_or(0), Some(*choice_index))
                    })
                    .collect();
                if cuts.first().is_none_or(|(start, _)| *start != 0) {
                    cuts.insert(0, (0, None));
                }
                let mut column = div().flex().flex_col().gap(px(2.));
                for (position, (start, choice)) in cuts.iter().enumerate() {
                    let end = cuts
                        .get(position + 1)
                        .map_or(text.len(), |(next, _)| next.saturating_sub(1));
                    let piece = text[*start..end.max(*start)].to_string();
                    let piece_spans = slice_spans(spans, *start..end.max(*start));
                    let body = div().flex_1().min_w_0().child(self.push_markdown_text(
                        piece,
                        &piece_spans,
                        cx,
                    ));
                    column = column.child(match choice {
                        Some(choice_index) => div()
                            .flex()
                            .gap(px(7.))
                            .child(self.render_reply_checkbox(
                                entry_index,
                                *choice_index,
                                picks.contains(choice_index),
                                cx,
                            ))
                            .child(body)
                            .into_any_element(),
                        None => body.into_any_element(),
                    });
                }
                Some(column.into_any_element())
            }
            _ => None,
        }
    }

    /// 返事の下のボタンの行（「推奨を承認」・選択肢があれば「承認」）。
    pub(crate) fn render_reply_answers(
        &self,
        entry_index: usize,
        prompts: &ReplyPrompts,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let mut row = div()
            .pt(px(2.))
            .flex()
            .flex_wrap()
            .items_center()
            .gap(px(8.))
            .text_size(px(12.));
        // 描いた時のスレッド（押した時に表示中のスレッドと比べる）。
        let thread_id = self.shown_thread_id();
        if prompts.recommendation.is_some() {
            let thread_id = thread_id.clone();
            row = row.child(self.reply_answer_button(
                "reply-recommend",
                SharedString::from(i18n::t!("agent.reply_recommend_approve")),
                SharedString::from(i18n::t!("agent.reply_recommend_tip")),
                true,
                cx.listener(move |this, _, _window, cx| {
                    cx.stop_propagation();
                    this.answer_reply(&thread_id, entry_index, ReplyAnswer::Recommendation, cx);
                }),
            ));
        }
        if !prompts.choices.is_empty() {
            let enabled = !self.reply_picks(entry_index).is_empty();
            let tip = if enabled {
                i18n::t!("agent.reply_choices_tip")
            } else {
                i18n::t!("agent.reply_choices_pick_first")
            };
            row = row.child(self.reply_answer_button(
                "reply-choices",
                SharedString::from(i18n::t!("agent.reply_choices_approve")),
                SharedString::from(tip),
                enabled,
                cx.listener(move |this, _, _window, cx| {
                    cx.stop_propagation();
                    this.answer_reply(&thread_id, entry_index, ReplyAnswer::Choices, cx);
                }),
            ));
        }
        row.into_any_element()
    }

    /// 枠つきの小さなボタン（会話の最後のボタンの「次へ」と同じ形・色相なし）。押せない時は文字を薄め、
    /// hover も押下も付けない。
    fn reply_answer_button(
        &self,
        id: &'static str,
        label: SharedString,
        tip: SharedString,
        enabled: bool,
        on_press: impl Fn(&MouseDownEvent, &mut Window, &mut App) + 'static,
    ) -> gpui::AnyElement {
        let theme = &self.theme;
        let (hover_face, active_face) = (theme.bg2, theme.bg3);
        div()
            .id(id)
            .debug_selector(move || id.to_string())
            .flex_none()
            .h(px(26.))
            .px(px(10.))
            .flex()
            .items_center()
            .whitespace_nowrap()
            .rounded(px(5.))
            .border_1()
            .border_color(theme.border)
            .bg(theme.bg1)
            .text_color(if enabled { theme.fg0 } else { theme.fg2 })
            .when(!enabled, |button| button.opacity(0.6))
            .tooltip(Tooltip::text(tip, theme.clone()))
            .child(label)
            .when(enabled, |button| {
                button
                    .cursor_pointer()
                    .hover(move |style| style.bg(hover_face))
                    .active(move |style| style.bg(active_face))
                    .on_mouse_down(MouseButton::Left, on_press)
            })
            .into_any_element()
    }
}

/// 見出しの大きさの足し分（transcript の本文の大きさに足す）。
pub(crate) fn heading_size_step(level: u8) -> f32 {
    match level {
        1 => 3.5,
        2 => 2.0,
        3 => 1.0,
        _ => 0.0,
    }
}

/// `range` に掛かる装飾を、その片の頭を 0 とした位置へずらして取り出す。
fn slice_spans(spans: &[markdown::Span], range: Range<usize>) -> Vec<markdown::Span> {
    spans
        .iter()
        .filter_map(|span| {
            let start = span.range.start.max(range.start);
            let end = span.range.end.min(range.end);
            (start < end).then(|| markdown::Span {
                range: start - range.start..end - range.start,
                kind: span.kind.clone(),
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn labels(prompts: &ReplyPrompts) -> Vec<(&str, &str)> {
        prompts
            .choices
            .iter()
            .map(|choice| (choice.label.as_str(), choice.title.as_str()))
            .collect()
    }

    fn read(source: &str) -> ReplyPrompts {
        analyze(&markdown::parse(source))
    }

    #[test]
    fn reads_a_recommendation_line() {
        let prompts = read("調べました。\n\n**推奨**: B（既存の描画を直す）\n\n理由は…");
        assert_eq!(
            prompts.recommendation.as_deref(),
            Some("推奨: B（既存の描画を直す）")
        );
        assert!(prompts.choices.is_empty());
        assert_eq!(
            read("→ おすすめは A です").recommendation.as_deref(),
            Some("おすすめは A です")
        );
        assert_eq!(
            read("Recommendation: go with B").recommendation.as_deref(),
            Some("Recommendation: go with B")
        );
        assert_eq!(
            read("- 推奨案: C").recommendation.as_deref(),
            Some("推奨案: C")
        );
    }

    #[test]
    fn a_bare_recommendation_heading_takes_the_next_line() {
        let prompts = read("## 推奨\n\nB で進めるのが安全です。\n\n詳しくは…");
        assert_eq!(
            prompts.recommendation.as_deref(),
            Some("推奨: B で進めるのが安全です。")
        );
    }

    #[test]
    fn words_that_merely_start_with_recommend_are_not_recommendations() {
        assert!(read("推奨しません。").recommendation.is_none());
        assert!(read("推奨度は低めです").recommendation.is_none());
        assert!(read("非推奨の API を外しました").recommendation.is_none());
        assert!(read("```\n推奨: A\n```").recommendation.is_none());
    }

    #[test]
    fn reads_lettered_choices_in_lists_headings_and_paragraph_lines() {
        let list =
            read("どちらにしますか。\n\n- **A.** 既存を直す\n- **B.** 作り直す\n- C) 何もしない");
        assert_eq!(
            labels(&list),
            vec![("A", "既存を直す"), ("B", "作り直す"), ("C", "何もしない")]
        );
        let headings = read("### 案A: 文面を読む\n本文\n\n### 案B: 書式を決める\n本文");
        assert_eq!(
            labels(&headings),
            vec![("A", "文面を読む"), ("B", "書式を決める")]
        );
        let lines = read("選べます:\nA: 速い\nB: 安全\n\nどうしますか");
        assert_eq!(labels(&lines), vec![("A", "速い"), ("B", "安全")]);
        assert_eq!(lines.choices[0].line_start, Some("選べます:\n".len()));
        let mixed = read("(A) 一つ目\n\n（B）二つ目\n\nＣ．三つ目\n\nD案 四つ目\n\nE — 五つ目");
        assert_eq!(
            labels(&mixed),
            vec![
                ("A", "一つ目"),
                ("B", "二つ目"),
                ("C", "三つ目"),
                ("D", "四つ目"),
                ("E", "五つ目")
            ]
        );
        let options = read("- Option 1: keep\n- Option 2: rewrite");
        assert_eq!(labels(&options), vec![("1", "keep"), ("2", "rewrite")]);
    }

    #[test]
    fn a_lone_label_or_a_broken_run_is_not_a_choice_list() {
        assert!(read("A: これだけ").choices.is_empty());
        assert!(read("- B. 途中から\n- C. 始まる").choices.is_empty());
        // 素の番号付きリストは手順にも使うので選択肢にしない。
        assert!(read("1. 開く\n2. 直す\n3. 閉じる").choices.is_empty());
        // 英単語の頭の大文字は記号ではない。
        assert!(read("API: 変更なし\n\nBuild: 通った").choices.is_empty());
        assert!(read("A.B のように書く\n\nB.C も").choices.is_empty());
        // 並びの後の本文中の記号は拾わない。
        let prompts = read("- A. 一\n- B. 二\n\nB: を選ぶ場合は…");
        assert_eq!(labels(&prompts), vec![("A", "一"), ("B", "二")]);
    }

    /// AI Review の指摘: 一覧の後の本文の `C:` と、別の節の `A:` `B:` を並びにしない。
    #[test]
    fn only_adjacent_labels_of_the_same_kind_form_a_choice_list() {
        // 一覧（A・B）の後の段落が `C:` で始まっても、選択肢は A・B だけ。
        let after_list = read("- A. 速い\n- B. 安全\n\nC: についての補足です");
        assert_eq!(labels(&after_list), vec![("A", "速い"), ("B", "安全")]);
        // 別の節の `A:` と `B:` は 1 つの並びにしない。
        let sections =
            read("## 速さ\n\nA: 計測した結果です\n\n本文\n\n## 安全\n\nB: 試験の結果です");
        assert!(sections.choices.is_empty(), "{:?}", labels(&sections));
        // 段落の途中で関係ない行を挟んだ `B:` も続きにしない。
        assert!(read("A: 一\n補足の行\nB: 二").choices.is_empty());
        // 違う深さのリスト項目は続きにしない。
        assert!(read("- A. 一\n  - B. 小項目").choices.is_empty());
        // 選択肢の説明の小項目は挟んでよい。
        let nested = read("- A. 一\n  - 理由\n- B. 二");
        assert_eq!(labels(&nested), vec![("A", "一"), ("B", "二")]);
        // 見出しの選択肢は本文を挟んでよいが、上の段の見出し（別の節）を挟むと続きにしない。
        assert!(read("### 案A: 一\n本文\n\n## 別の話\n\n### 案B: 二")
            .choices
            .is_empty());
    }

    /// AI Review の指摘: 記号で始まる説明の小項目を挟んでも、外側の並びは消えない。
    #[test]
    fn labelled_sub_items_do_not_break_the_outer_choice_list() {
        let prompts = read("- A. 一\n  - A. 補足\n  - B. もう一つの補足\n- B. 二\n- C. 三");
        assert_eq!(
            labels(&prompts),
            vec![("A", "一"), ("B", "二"), ("C", "三")]
        );
        // 外側の項目（0・3・4 番目のブロック）だけで、小項目には箱を置かない。
        let blocks: Vec<usize> = prompts.choices.iter().map(|choice| choice.block).collect();
        assert_eq!(blocks, vec![0, 3, 4]);
    }

    /// AI Review の指摘: 別の節に入った後の入れ子の選択肢は、前の節の選択肢の説明と見なさない。
    #[test]
    fn nested_choices_in_another_section_are_not_skipped_as_sub_items() {
        let prompts = read("- A. 用語の説明\n\n## 実装\n\n- 実装案\n  - A. 速い\n  - B. 安全");
        assert_eq!(labels(&prompts), vec![("A", "速い"), ("B", "安全")]);
        // 別の節に入らなくても、間に浅い項目（`- 実装案`）を挟めば前の A の配下ではない。
        let sibling = read("- A. 用語の説明\n- 実装案\n  - A. 速い\n  - B. 安全");
        assert_eq!(labels(&sibling), vec![("A", "速い"), ("B", "安全")]);
    }

    /// AI Review の指摘: 記号つきの下の段の見出しを挟んでも、外側の見出しの並びは消えない。
    #[test]
    fn labelled_sub_headings_do_not_break_the_outer_heading_list() {
        let source = "### 案A: 既存を直す\n\n#### B: 補足\n\n本文\n\n### 案B: 作り直す\n\n本文";
        let prompts = read(source);
        assert_eq!(
            labels(&prompts),
            vec![("A", "既存を直す"), ("B", "作り直す")]
        );
        // 外側の見出し（0・3 番目のブロック）だけに箱を置く。
        let blocks: Vec<usize> = prompts.choices.iter().map(|choice| choice.block).collect();
        assert_eq!(blocks, vec![0, 3]);
        // 上の段の見出し（別の節）の後の下の段の見出しは、前の選択肢の説明ではない。
        let sections = read("### 案A: 一\n\n## 別の節\n\n#### 案A: 速い\n\n#### 案B: 安全");
        assert_eq!(labels(&sections), vec![("A", "速い"), ("B", "安全")]);
    }

    /// AI Review の指摘: 見出しの選択肢の間の本文が記号で始まっても、外側の見出しの並びは消えない。
    #[test]
    fn labelled_body_text_under_a_heading_choice_does_not_break_the_list() {
        let prompts = read(
            "### 案A: 既存を直す\n\nA: 変更箇所は一つです\n\n- A. 小さい\n- B. 速い\n\n### 案B: 作り直す\n\n本文",
        );
        assert_eq!(
            labels(&prompts),
            vec![("A", "既存を直す"), ("B", "作り直す")]
        );
        // 別の節（同じか上の段の見出し）に入った後の本文の並びは、新しい並びとして読む。
        let sections = read("### 案A: 一\n\n## 別の節\n\n- A. 速い\n- B. 安全");
        assert_eq!(labels(&sections), vec![("A", "速い"), ("B", "安全")]);
    }

    /// AI Review の指摘: 推奨が無いと言う行は推奨にしない。その後の本当の推奨は拾う。
    #[test]
    fn a_line_saying_there_is_no_recommendation_is_not_a_recommendation() {
        for source in [
            "推奨はありません。",
            "推奨は特にありません",
            "推奨: なし",
            "推奨案: 無し",
            "おすすめはないです",
            "Recommendation: none",
            "Recommendation: N/A",
            "## 推奨\n\nなし",
        ] {
            assert!(read(source).recommendation.is_none(), "{source}");
        }
        assert_eq!(
            read("推奨はありません。\n\nあえて言えば\n\n推奨: B で進める")
                .recommendation
                .as_deref(),
            Some("推奨: B で進める")
        );
        // 「無い」で始まらない中身は推奨のまま。
        assert_eq!(
            read("推奨: 何もしない案 C").recommendation.as_deref(),
            Some("推奨: 何もしない案 C")
        );
    }

    /// AI Review の指摘: 語だけの推奨の見出しの直後が別の節の見出しなら、それを推奨の中身にしない。
    #[test]
    fn an_empty_recommendation_section_does_not_take_the_next_section_heading() {
        assert!(read("## 推奨\n\n## 未解決の問題\n\n- 試験が遅い")
            .recommendation
            .is_none());
        assert!(read("### 推奨\n\n## 次の節").recommendation.is_none());
        // 下の段の見出しは推奨の節の中身。
        assert_eq!(
            read("## 推奨\n\n### B で進める\n\n理由")
                .recommendation
                .as_deref(),
            Some("推奨: B で進める")
        );
        // 段落の `推奨:` の後の見出しは別の節。
        assert!(read("推奨:\n\n## 未解決の問題").recommendation.is_none());
    }

    #[test]
    fn a_recommendation_word_alone_in_a_paragraph_takes_the_next_line() {
        assert_eq!(
            read("まとめ\n推奨:\nB で進める").recommendation.as_deref(),
            Some("推奨: B で進める")
        );
        assert_eq!(
            read("推奨:\n\n- A を選ぶ").recommendation.as_deref(),
            Some("推奨: A を選ぶ")
        );
        assert!(read("推奨:\n\n```\ncode\n```").recommendation.is_none());
    }

    #[test]
    fn a_reply_without_recommendation_or_choices_is_empty() {
        assert!(read("設定の読み込みを 1 か所にまとめました。\n\n- `load_settings` を追加\n- 呼び出し元 3 か所を置き換え").is_empty());
    }

    #[test]
    fn builds_the_lines_sent_for_picked_choices() {
        let prompts = read("- A. 既存を直す\n- B. 作り直す\n- C.");
        let picked = [&prompts.choices[0], &prompts.choices[2]];
        assert_eq!(choices_lines(picked), "- A: 既存を直す\n- C");
        let message = choices_message(picked);
        assert!(message.ends_with("\n- A: 既存を直す\n- C"), "{message}");
        let message = recommendation_message("推奨: B");
        assert!(message.contains("> 推奨: B"), "{message}");
    }

    #[test]
    fn slices_spans_to_a_piece_of_a_paragraph() {
        let spans = vec![markdown::Span {
            range: 2..8,
            kind: markdown::SpanKind::Strong,
        }];
        assert_eq!(
            slice_spans(&spans, 5..12),
            vec![markdown::Span {
                range: 0..3,
                kind: markdown::SpanKind::Strong,
            }]
        );
        assert!(slice_spans(&spans, 8..12).is_empty());
    }

    /// 会話の最後の返事に答えのボタンが出て、押すとその答えが人の発話としてスレッドに届く。
    /// 選んでいない間は「承認」が送らない。答えた後・生成中・古い返事にはボタンを出さない。
    #[gpui::test]
    fn answering_a_reply_sends_the_picked_choices_to_the_thread(cx: &mut gpui::TestAppContext) {
        let settings_path = std::env::temp_dir().join(format!(
            "necoder_agent_reply_choices_{}_{}.json",
            std::process::id(),
            now_unix_ms()
        ));
        std::fs::write(
            &settings_path,
            r#"{"onboarded":true,"agent_prewarm":false}"#,
        )
        .expect("設定を書ける");
        cx.update(|cx| settings::init(Some(settings_path.clone()), None, cx));
        let (panel, cx) = cx.add_window_view(|_window, cx| AgentPanel::new(Theme::dark(), cx));
        panel.update(cx, |panel, cx| {
            let active = panel.active;
            let (command_tx, mut command_rx) = mpsc::unbounded::<SessionCommand>();
            panel.threads[active].command_tx = Some(command_tx);
            panel.dest_cwd = Some(std::env::temp_dir());
            panel.threads[active].entries = vec![
                Entry::User("どう直す？".into()),
                Entry::Agent("- A. 古い返事の案\n- B. もう一つ".into()),
                Entry::User("続けて".into()),
                Entry::Agent(
                    "案は 3 つです。\n\n- **A.** 既存を直す\n- **B.** 作り直す\n- **C.** 何もしない\n\n推奨: A（差分が小さい）"
                        .into(),
                ),
            ];
            let last = 3;
            let shown = panel.threads[active].id.clone();
            assert_eq!(panel.reply_prompt_entry(), Some(last));
            assert!(panel.reply_prompts_at(1).is_none(), "古い返事には出さない");
            let prompts = panel.reply_prompts_at(last).expect("推奨と選択肢を読む");
            assert_eq!(prompts.recommendation.as_deref(), Some("推奨: A（差分が小さい）"));
            assert_eq!(prompts.choices.len(), 3);

            // 生成中は出さない。
            panel.threads[active].running = true;
            assert!(panel.reply_prompts_at(last).is_none());
            panel.threads[active].running = false;

            // 何も選んでいない時の「承認」は送らない。
            assert!(!panel.answer_reply(&shown, last, ReplyAnswer::Choices, cx));
            assert_eq!(panel.threads[active].entries.len(), 4);

            panel.toggle_reply_choice(&shown, last, 2, cx);
            panel.toggle_reply_choice(&shown, last, 0, cx);
            panel.toggle_reply_choice(&shown, last, 1, cx);
            panel.toggle_reply_choice(&shown, last, 1, cx);
            assert_eq!(panel.reply_picks(last), BTreeSet::from([0, 2]));
            assert!(panel.answer_reply(&shown, last, ReplyAnswer::Choices, cx));
            let expected = choices_message([&prompts.choices[0], &prompts.choices[2]]);
            assert!(matches!(
                panel.threads[active].entries.last(),
                Some(Entry::User(text)) if text.as_ref() == expected
            ));
            assert!(expected.contains("- A: 既存を直す\n- C: 何もしない"), "{expected}");
            match command_rx.try_recv() {
                Ok(SessionCommand::Prompt(text)) => assert!(text.ends_with(&expected), "{text}"),
                other => panic!("prompt が送られていない: {other:?}"),
            }
            // 答えた後はボタンを出さない（人の発話が後ろにある）。
            assert!(panel.reply_prompts_at(last).is_none());
            assert!(panel.reply_picks(last).is_empty(), "選んだ物は捨てる");

            // 推奨の承認。
            panel.threads[active].running = false;
            panel.threads[active]
                .entries
                .push(Entry::Agent("推奨: B で進めます".into()));
            let next = panel.threads[active].entries.len() - 1;
            assert!(panel.answer_reply(&shown, next, ReplyAnswer::Recommendation, cx));
            assert!(matches!(
                panel.threads[active].entries.last(),
                Some(Entry::User(text)) if text.as_ref() == recommendation_message("推奨: B で進めます")
            ));
        });
        std::fs::remove_file(settings_path).ok();
    }

    /// AI Review の指摘: スレッドを切り替えた後に古い画面のボタンの押下が届いても、切り替え先の同じ番号の
    /// 返事には効かない（描いた時のスレッド id と比べる）。
    #[gpui::test]
    fn a_press_drawn_for_another_thread_does_nothing(cx: &mut gpui::TestAppContext) {
        let settings_path = std::env::temp_dir().join(format!(
            "necoder_agent_reply_choices_switch_{}_{}.json",
            std::process::id(),
            now_unix_ms()
        ));
        std::fs::write(
            &settings_path,
            r#"{"onboarded":true,"agent_prewarm":false}"#,
        )
        .expect("設定を書ける");
        cx.update(|cx| settings::init(Some(settings_path.clone()), None, cx));
        let (panel, cx) = cx.add_window_view(|_window, cx| AgentPanel::new(Theme::dark(), cx));
        panel.update(cx, |panel, cx| {
            let first = panel.active;
            let second = panel.new_thread_index(cx);
            for (thread, reply) in [
                (first, "- A. 一の案\n- B. 一の別案\n\n推奨: A"),
                (second, "- A. 二の案\n- B. 二の別案\n\n推奨: B"),
            ] {
                panel.threads[thread].entries =
                    vec![Entry::User("どうする？".into()), Entry::Agent(reply.into())];
            }
            let entry_index = 1;
            // 1 つ目のスレッドを描いた所で、2 つ目へ切り替えた（ボタンは 1 つ目の id を持ったまま）。
            panel.switch_thread(first, cx);
            let drawn = panel.threads[first].id.clone();
            panel.switch_thread(second, cx);
            assert_eq!(panel.active, second);
            assert!(
                panel.reply_prompts_at(entry_index).is_some(),
                "切り替え先にも推奨がある"
            );

            assert!(!panel.toggle_reply_choice(&drawn, entry_index, 0, cx));
            assert!(
                panel.reply_picks(entry_index).is_empty(),
                "切り替え先の選択は動かない"
            );
            assert!(!panel.answer_reply(&drawn, entry_index, ReplyAnswer::Recommendation, cx));
            assert_eq!(
                panel.threads[second].entries.len(),
                2,
                "切り替え先へ送らない"
            );
            assert_eq!(
                panel.threads[first].entries.len(),
                2,
                "裏のスレッドへも送らない"
            );

            // 切り替え先を描き直した後のボタン（2 つ目の id）なら効く。
            let shown = panel.threads[second].id.clone();
            assert!(panel.toggle_reply_choice(&shown, entry_index, 1, cx));
            assert_eq!(panel.reply_picks(entry_index), BTreeSet::from([1]));
        });
        std::fs::remove_file(settings_path).ok();
    }
}
