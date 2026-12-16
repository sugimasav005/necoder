//! AI Review の経緯（FLEET-V2 §4.5）: 2 回目からの依頼に、前回までの指摘・担当の判定・人間の指示を渡す。
//!
//! - レビュー 1 回 = [`ReviewRound`]。判定の行まで返したレビューだけを残す（中断・失敗は残さない）
//! - 担当の判定は、**necoder が結果を渡した文への返事**だけを取る（`PanelEvent::TurnExchanges` の送った文で
//!   見分ける）。その後に人間が担当へ書いた文と、それへの報告を足していく
//! - 担当の文章を解析して「却下の一覧」を作らない。見送りを決めるのは人間なので、原文を区切って渡し、
//!   人間の返事が無ければ未決と書く
//! - 正は DB の `ai_review_rounds`（1 回 = 1 行）。指摘や報告の全文なので、Captain が読む台帳
//!   （`task_events`）には混ぜない
use super::ai_review::ReviewVerdict;
use crate::workspace::*;

/// 依頼に入れる経緯の上限（バイト・見出しと頼み方の文を含む）。差分の枠（`REVIEW_PATCH_LIMIT`）とは別。
pub(crate) const REVIEW_HISTORY_LIMIT: usize = 40 * 1024;
/// 1 回分だけで上限を超える時、本文 1 つをここまでは縮める（バイト）。
const MIN_CLIPPED_TEXT: usize = 512;
/// 本文の囲みの最短の長さ（本文の中の ` の並びの方が長ければ、それより 1 つ長くする）。
const MIN_FENCE: usize = 4;

/// 人間が担当へ書いた文と、それを受けた担当の報告。
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct ReviewAnswer {
    instruction: String,
    /// 走り切ったターンの返事（まだ・中断なら `None`）。
    report: Option<String>,
}

/// 終わった AI Review 1 回分。
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct ReviewRound {
    /// DB の行の id（DB の無い窓では `None`）。
    #[serde(skip)]
    id: Option<i64>,
    reviewer: String,
    verdict: ReviewVerdict,
    /// レビュー担当の返事の全文（指摘なしなら空）。
    findings: String,
    /// 結果を渡した担当のスレッドの永続 id。`None` = もう書き足さない。
    owner_thread: Option<String>,
    judgement: Option<String>,
    answers: Vec<ReviewAnswer>,
}

impl ReviewRound {
    /// 指摘なし。その旨だけを残す。
    pub(crate) fn lgtm(reviewer: &str) -> Self {
        Self {
            id: None,
            reviewer: reviewer.to_string(),
            verdict: ReviewVerdict::Lgtm,
            findings: String::new(),
            owner_thread: None,
            judgement: None,
            answers: Vec::new(),
        }
    }

    /// 指摘あり。`owner_thread` = 判定を頼んだ担当のスレッド。
    pub(crate) fn changes(reviewer: &str, findings: &str, owner_thread: Option<String>) -> Self {
        Self {
            verdict: ReviewVerdict::Changes,
            findings: findings.to_string(),
            owner_thread,
            ..Self::lgtm(reviewer)
        }
    }

    #[cfg(test)]
    pub(crate) fn owner_thread(&self) -> Option<String> {
        self.owner_thread.clone()
    }
}

/// 1 つの Task の経緯。
#[derive(Debug, Default)]
pub(crate) struct ReviewHistory {
    /// 古い順。
    rounds: Vec<ReviewRound>,
    /// 最後の回の結果を担当へ渡した文（この文への返事が判定）。起動している間だけ。
    handoff: Option<String>,
    /// 人間が書いたが、まだ担当に届いていない文（送信待ち）。届く前に取り消せるので、届いてから残す。
    queued: Vec<String>,
}

impl ReviewHistory {
    /// このスレッドを担当として書き足している最後の回。
    fn open_round(&self, thread_id: &str) -> Option<usize> {
        let last = self.rounds.len().checked_sub(1)?;
        (self.rounds[last].owner_thread.as_deref() == Some(thread_id)).then_some(last)
    }

    /// 終わったターンを取り込む。変わった回の添字を返す。
    fn absorb(
        &mut self,
        thread_id: &str,
        exchanges: &[agent_panel::TurnExchange],
        completed: bool,
    ) -> Vec<usize> {
        let mut changed = Vec::new();
        for exchange in exchanges {
            let reply = Some(exchange.reply.trim())
                .filter(|reply| completed && !reply.is_empty())
                .map(str::to_string);
            let open = self.open_round(thread_id);
            if exchange.automatic {
                // 背景のジョブが終わった知らせなど: 人間に頼まれた作業の続きの報告として足す。
                let answer = open.and_then(|index| self.rounds[index].answers.last_mut());
                if let (Some(index), Some(answer), Some(reply)) = (open, answer, reply) {
                    answer.report = Some(match answer.report.take() {
                        Some(report) => format!("{report}\n\n{reply}"),
                        None => reply,
                    });
                    changed.push(index);
                }
                continue;
            }
            if let Some(index) = open {
                let is_handoff = self
                    .handoff
                    .as_deref()
                    .is_some_and(|handoff| same_prompt(&exchange.prompt, handoff));
                if is_handoff {
                    if reply.is_some() {
                        self.rounds[index].judgement = reply;
                        changed.push(index);
                    }
                    continue;
                }
                if let Some(position) = self
                    .queued
                    .iter()
                    .position(|queued| same_prompt(&exchange.prompt, queued))
                {
                    let instruction = self.queued.remove(position);
                    self.rounds[index].answers.push(ReviewAnswer {
                        instruction,
                        report: None,
                    });
                    changed.push(index);
                }
            }
            // 次のレビューの結果が先に届いていることもあるので、前の回の指示まで探す。
            let Some(reply) = reply else { continue };
            let answered = self.rounds.iter_mut().enumerate().rev().find_map(|(index, round)| {
                if round.owner_thread.as_deref() != Some(thread_id) {
                    return None;
                }
                let answer = round
                    .answers
                    .iter_mut()
                    .rev()
                    .find(|answer| same_prompt(&exchange.prompt, &answer.instruction))?;
                Some((index, answer))
            });
            if let Some((index, answer)) = answered {
                answer.report = Some(reply);
                changed.push(index);
            }
        }
        changed.sort_unstable();
        changed.dedup();
        changed
    }
}

/// transcript の発話が、送った文と同じか（画像を添えた発話は後ろに `▦ 名前` が付く）。
fn same_prompt(shown: &str, sent: &str) -> bool {
    shown
        .strip_prefix(sent)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with("\n\n▦ "))
}

/// 依頼に入れる経緯の節。経緯が無ければ `None`。`limit` を超えたら古い回から省いて、その旨を書く。
/// 1 回分だけで超える時は、その回の長い本文の途中を省く。
pub(crate) fn history_section(rounds: &[ReviewRound], limit: usize) -> Option<String> {
    if rounds.is_empty() {
        return None;
    }
    let omitted_note = |count: usize| {
        i18n::t!("fleet.ai_review_history_omitted", "limit" => limit / 1024, "count" => count)
    };
    let mut section = format!(
        "{}\n\n{}",
        i18n::t!("fleet.ai_review_history_heading"),
        i18n::t!("fleet.ai_review_history_intro")
    );
    // 省いた旨の 1 行の分も先に取っておく。
    let mut budget = limit.saturating_sub(section.len() + omitted_note(rounds.len()).len() + 2);
    let mut shown = Vec::new();
    for (index, round) in rounds.iter().enumerate().rev() {
        let number = index + 1;
        let mut text = render_round(number, round, usize::MAX, 0);
        if text.len() + 2 > budget {
            if !shown.is_empty() {
                break;
            }
            text = fit_round(number, round, budget.saturating_sub(2));
        }
        budget = budget.saturating_sub(text.len() + 2);
        shown.push(text);
    }
    let omitted = rounds.len() - shown.len();
    if omitted > 0 {
        section.push_str("\n\n");
        section.push_str(&omitted_note(omitted));
    }
    for text in shown.iter().rev() {
        section.push_str("\n\n");
        section.push_str(text);
    }
    Some(section)
}

/// 1 回分を `budget` に収める。まず本文を縮め、それでも入らなければ古いやり取りから省く。
fn fit_round(number: usize, round: &ReviewRound, budget: usize) -> String {
    let mut text_limit = budget / 2;
    let mut skipped = 0;
    loop {
        let text = render_round(number, round, text_limit, skipped);
        if text.len() <= budget {
            return text;
        }
        if text_limit > MIN_CLIPPED_TEXT {
            text_limit = (text_limit / 2).max(MIN_CLIPPED_TEXT);
        } else if skipped < round.answers.len() {
            skipped += 1;
        } else {
            return text;
        }
    }
}

/// 1 回分の文。本文は翻訳の差し込みに通さず、囲んで後ろへ足す。`skipped` = 省く古いやり取りの数。
fn render_round(number: usize, round: &ReviewRound, text_limit: usize, skipped: usize) -> String {
    let heading = match round.verdict {
        ReviewVerdict::Lgtm => {
            return format!(
                "## {}",
                i18n::t!(
                    "fleet.ai_review_history_round_lgtm",
                    "number" => number,
                    "reviewer" => round.reviewer
                )
            );
        }
        ReviewVerdict::Changes => i18n::t!(
            "fleet.ai_review_history_round_changes",
            "number" => number,
            "reviewer" => round.reviewer
        ),
    };
    let quote = |heading: String, text: &str| format!("{heading}\n{}", fenced(&clip(text, text_limit)));
    let mut parts = vec![
        format!("## {heading}"),
        quote(i18n::t!("fleet.ai_review_history_findings"), &round.findings),
        match &round.judgement {
            Some(judgement) => quote(i18n::t!("fleet.ai_review_history_judgement"), judgement),
            None => i18n::t!("fleet.ai_review_history_no_judgement"),
        },
    ];
    if round.answers.is_empty() {
        parts.push(i18n::t!("fleet.ai_review_history_undecided"));
    }
    if skipped > 0 {
        parts.push(i18n::t!("fleet.ai_review_history_answers_omitted", "count" => skipped));
    }
    for answer in round.answers.iter().skip(skipped) {
        parts.push(quote(
            i18n::t!("fleet.ai_review_history_instruction"),
            &answer.instruction,
        ));
        parts.push(match &answer.report {
            Some(report) => quote(i18n::t!("fleet.ai_review_history_report"), report),
            None => i18n::t!("fleet.ai_review_history_no_report"),
        });
    }
    parts.join("\n\n")
}

/// 本文を囲む。本文の中の ` の並びより長い囲みにする（中の ``` で閉じない）。
fn fenced(text: &str) -> String {
    let longest = text
        .split(|character| character != '`')
        .map(str::len)
        .max()
        .unwrap_or(0);
    let fence = "`".repeat((longest + 1).max(MIN_FENCE));
    format!("{fence}text\n{}\n{fence}", text.trim_end())
}

/// 長い本文は頭と末尾を残して途中を省く（指摘は大事な順に頭から・報告は結論が末尾に来やすい）。
fn clip(text: &str, limit: usize) -> std::borrow::Cow<'_, str> {
    if text.len() <= limit {
        return text.into();
    }
    let mut head = limit / 2;
    while !text.is_char_boundary(head) {
        head -= 1;
    }
    let mut tail = text.len() - limit / 2;
    while !text.is_char_boundary(tail) {
        tail += 1;
    }
    format!(
        "{}\n{}\n{}",
        &text[..head],
        i18n::t!("fleet.ai_review_history_clipped"),
        &text[tail..]
    )
    .into()
}

impl Workspace {
    /// Task の経緯（最初に要る時に DB から読む）。DB の読み書きはスレッドの保存（`persist_thread`）と同じく
    /// その場で行う — 続けて書き足すので、背景へ投げると順序が入れ替わりうる。
    fn ai_review_history_mut(&mut self, space: &SpaceId) -> &mut ReviewHistory {
        let storage = self.persistence.storage.as_ref();
        self.chrome
            .ai_review_history
            .entry(space.clone())
            .or_insert_with(|| ReviewHistory {
                rounds: storage
                    .map(|storage| load_rounds(storage, space))
                    .unwrap_or_default(),
                ..ReviewHistory::default()
            })
    }

    /// 次の AI Review の依頼に入れる経緯（古い順）。
    pub(crate) fn ai_review_rounds(&mut self, space: &SpaceId) -> Vec<ReviewRound> {
        self.ai_review_history_mut(space).rounds.clone()
    }

    /// necoder が頼んだ AI Review が終わった。`round` が `None`（判定の行が無い返事）なら経緯には足さない。
    /// どちらでも担当の次の返事はこの結果へのものなので、前の回への書き足しはここで終える。
    pub(crate) fn record_ai_review_round(
        &mut self,
        space: &SpaceId,
        round: Option<ReviewRound>,
        handoff: String,
    ) {
        let history = self.ai_review_history_mut(space);
        history.handoff = Some(handoff);
        history.queued.clear(); // この結果が出る前に書かれた文は、この結果への返事ではない
        let position = match round {
            Some(round) => {
                history.rounds.push(round);
                history.rounds.len() - 1
            }
            None => {
                let Some(last) = history.rounds.last_mut() else {
                    return;
                };
                last.owner_thread = None;
                history.rounds.len() - 1
            }
        };
        self.save_ai_review_round(space, position);
    }

    /// 人間が担当のスレッドへ文を送った（`HumanSend` とスマホ）。送信待ちなら、届いてから残す。
    pub(crate) fn note_ai_review_instruction(
        &mut self,
        session_index: usize,
        panel: &Entity<AgentPanel>,
        thread_id: &str,
        text: &str,
        cx: &App,
    ) {
        let Some(space) = self.ai_review_task(session_index) else {
            return;
        };
        let queued = panel.read(cx).has_queued_prompt(thread_id, text);
        let history = self.ai_review_history_mut(&space);
        let Some(index) = history.open_round(thread_id) else {
            return;
        };
        if queued {
            history.queued.push(text.to_string());
            return;
        }
        history.rounds[index].answers.push(ReviewAnswer {
            instruction: text.to_string(),
            report: None,
        });
        self.save_ai_review_round(&space, index);
    }

    /// スレッドのターンが終わった（`notifications.rs` から）。担当の判定と報告を経緯へ書き足す。
    pub(crate) fn note_ai_review_exchanges(
        &mut self,
        session_index: usize,
        thread_id: &str,
        exchanges: &[agent_panel::TurnExchange],
        completed: bool,
    ) {
        let Some(space) = self.ai_review_task(session_index) else {
            return;
        };
        let changed = self
            .ai_review_history_mut(&space)
            .absorb(thread_id, exchanges, completed);
        for index in changed {
            self.save_ai_review_round(&space, index);
        }
    }

    /// 同じフォルダに新しい Task を作った。id は worktree の場所から決まるので、前の Task の経緯を捨てる。
    pub(crate) fn forget_ai_review_history(&mut self, space: &SpaceId) {
        self.chrome
            .ai_review_history
            .insert(space.clone(), ReviewHistory::default());
        if let Some(storage) = self.persistence.storage.as_ref() {
            if let Err(error) = storage.clear_ai_review_rounds(space.as_str()) {
                eprintln!("前の Task の AI Review の経緯を消せない: {error:#}");
            }
        }
    }

    /// AI Review の対象になる Task の id（統合先なら `None`）。
    fn ai_review_task(&self, session_index: usize) -> Option<SpaceId> {
        self.project_sessions
            .projects
            .get(session_index)
            .filter(|slot| !slot.task_space.is_integration())
            .map(|slot| slot.task_space.id.clone())
    }

    fn save_ai_review_round(&mut self, space: &SpaceId, index: usize) {
        let Some(storage) = self.persistence.storage.clone() else {
            return;
        };
        let Some(round) = self
            .chrome
            .ai_review_history
            .get_mut(space)
            .and_then(|history| history.rounds.get_mut(index))
        else {
            return;
        };
        let saved = serde_json::to_string(round)
            .map_err(anyhow::Error::from)
            .and_then(|payload| match round.id {
                Some(id) => storage.update_ai_review_round(id, &payload),
                None => {
                    round.id = Some(storage.insert_ai_review_round(space.as_str(), &payload)?);
                    Ok(())
                }
            });
        if let Err(error) = saved {
            eprintln!("AI Review の経緯を保存できない: {error:#}");
        }
    }
}

/// DB から読む。読めない行は飛ばす（1 行のために残りの経緯を失わない）。
fn load_rounds(storage: &storage::Storage, space: &SpaceId) -> Vec<ReviewRound> {
    let rows = match storage.load_ai_review_rounds(space.as_str()) {
        Ok(rows) => rows,
        Err(error) => {
            eprintln!("AI Review の経緯を読めない: {error:#}");
            return Vec::new();
        }
    };
    rows.into_iter()
        .filter_map(|(id, payload)| match serde_json::from_str::<ReviewRound>(&payload) {
            Ok(round) => Some(ReviewRound {
                id: Some(id),
                ..round
            }),
            Err(error) => {
                eprintln!("AI Review の経緯の行 {id} を読めない: {error}");
                None
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const OWNER: &str = "owner";

    /// どれかのロケールの `key` の文が入っているか（共有のロケールはほかの試験が並列で替える）。
    fn says(text: &str, key: &str) -> bool {
        i18n::available_locales().into_iter().any(|locale| {
            let template = i18n::translate_in(locale, key).expect("文がある");
            template
                .split("%{")
                .map(|piece| piece.split_once('}').map_or(piece, |(_, literal)| literal))
                .all(|literal| text.contains(literal))
        })
    }

    fn exchange(prompt: &str, reply: &str) -> agent_panel::TurnExchange {
        agent_panel::TurnExchange {
            prompt: prompt.to_string().into(),
            automatic: false,
            reply: reply.to_string(),
        }
    }

    fn history(findings: &str) -> ReviewHistory {
        ReviewHistory {
            rounds: vec![ReviewRound::changes(
                "AI Review（Codex）",
                findings,
                Some(OWNER.to_string()),
            )],
            handoff: Some("渡した文".to_string()),
            queued: Vec::new(),
        }
    }

    fn answered(findings: &str, instruction: &str, report: &str) -> ReviewRound {
        ReviewRound {
            judgement: Some(format!("{findings} の判定")),
            answers: vec![ReviewAnswer {
                instruction: instruction.to_string(),
                report: Some(report.to_string()),
            }],
            ..ReviewRound::changes("AI Review（Codex）", findings, None)
        }
    }

    #[test]
    fn a_first_review_has_no_history() {
        assert_eq!(history_section(&[], REVIEW_HISTORY_LIMIT), None);
    }

    /// 判定として拾うのは、渡した文への走り切った返事だけ。別のスレッド・前からの作業・中断は拾わない。
    #[test]
    fn only_the_reply_to_the_handoff_becomes_the_judgement() {
        let mut history = history("- 指摘");
        assert!(history.absorb("other", &[exchange("渡した文", "別の担当")], true).is_empty());
        assert!(history.absorb(OWNER, &[exchange("前からの依頼", "関係ない報告")], true).is_empty());
        assert!(history.absorb(OWNER, &[exchange("渡した文", "途中まで")], false).is_empty());
        assert!(history.absorb(OWNER, &[exchange("渡した文", " ")], true).is_empty());
        assert_eq!(history.rounds[0].judgement, None);
        assert_eq!(history.absorb(OWNER, &[exchange("渡した文", "1 は直すべき")], true), [0]);
        assert!(history.absorb(OWNER, &[exchange("この関数は何?", "説明")], true).is_empty());
        assert_eq!(history.rounds[0].judgement.as_deref(), Some("1 は直すべき"));
        assert!(history.rounds[0].answers.is_empty(), "人間の文ではない");
    }

    /// 送信待ちに積んだ指示は、届いたターンで残る。差し込みなら同じターンの中で判定と報告を分ける。
    /// 届く前に取り消した指示は残らない。
    #[test]
    fn queued_and_steered_instructions_are_kept_when_they_are_delivered() {
        let mut history = history("- 指摘");
        history.queued = vec!["1 だけ直して".to_string(), "取り消した".to_string()];
        history.absorb(
            OWNER,
            &[
                exchange("渡した文", "2 は不要"),
                exchange("1 だけ直して\n\n▦ 画面.png", "1 を直した"),
            ],
            true,
        );
        assert_eq!(history.rounds[0].judgement.as_deref(), Some("2 は不要"));
        assert_eq!(
            history.rounds[0].answers,
            [ReviewAnswer {
                instruction: "1 だけ直して".to_string(),
                report: Some("1 を直した".to_string()),
            }]
        );
        // 背景のジョブの知らせへの返事は、頼まれた作業の続きの報告。
        let notice = agent_panel::TurnExchange {
            automatic: true,
            ..exchange("ジョブが終わった", "試験も通った")
        };
        history.absorb(OWNER, &[notice], true);
        assert_eq!(
            history.rounds[0].answers[0].report.as_deref(),
            Some("1 を直した\n\n試験も通った")
        );
    }

    /// 人間の返事が無ければ未決と書く。判定がまだ・報告がまだも、それと分かる。
    #[test]
    fn an_unanswered_round_is_marked_undecided() {
        let mut round = ReviewRound::changes("AI Review（Codex）", "- 指摘", None);
        let pending = history_section(&[round.clone()], REVIEW_HISTORY_LIMIT).expect("経緯");
        assert!(says(&pending, "fleet.ai_review_history_undecided"), "{pending}");
        assert!(says(&pending, "fleet.ai_review_history_no_judgement"), "{pending}");
        round.answers.push(ReviewAnswer {
            instruction: "OK です".to_string(),
            report: None,
        });
        let replied = history_section(&[round], REVIEW_HISTORY_LIMIT).expect("経緯");
        assert!(!says(&replied, "fleet.ai_review_history_undecided"), "{replied}");
        assert!(says(&replied, "fleet.ai_review_history_no_report"), "{replied}");
    }

    /// 上限を超えたら古い回から省き、省いた数を書く。回の番号は通しのまま。
    #[test]
    fn the_oldest_rounds_are_left_out_over_the_limit() {
        let rounds: Vec<ReviewRound> = (1..=4)
            .map(|number| {
                answered(&format!("指摘{number} {}", "x".repeat(3000)), "直して", "直した")
            })
            .collect();
        let limit = 12 * 1024;
        let section = history_section(&rounds, limit).expect("経緯");
        assert!(section.len() <= limit, "{}", section.len());
        assert!(!section.contains("指摘1") && section.contains("指摘4"), "{section}");
        assert!(says(&section, "fleet.ai_review_history_omitted"), "{section}");
        let whole = history_section(&rounds, REVIEW_HISTORY_LIMIT).expect("経緯");
        assert!(whole.contains("指摘1") && !says(&whole, "fleet.ai_review_history_omitted"));
    }

    /// 最後の 1 回だけで上限を超えても、途中を省いて収める（人間の短い指示は残る）。
    #[test]
    fn a_single_huge_round_is_clipped_to_the_limit() {
        let mut round = answered(&"指摘".repeat(40_000), "2 は見送り", &"報告".repeat(40_000));
        let section = history_section(&[round.clone()], REVIEW_HISTORY_LIMIT).expect("経緯");
        assert!(section.len() <= REVIEW_HISTORY_LIMIT, "{}", section.len());
        assert!(section.contains("2 は見送り"));
        assert!(says(&section, "fleet.ai_review_history_clipped"));

        round.answers = vec![round.answers[0].clone(); 200];
        round.answers[199].instruction = "最後の指示".to_string();
        let section = history_section(&[round], REVIEW_HISTORY_LIMIT).expect("経緯");
        assert!(section.len() <= REVIEW_HISTORY_LIMIT, "{}", section.len());
        assert!(section.contains("最後の指示"));
        assert!(says(&section, "fleet.ai_review_history_answers_omitted"));
    }

    /// 本文の `%{…}` はそのまま残り、``` や ```` を含んでいても囲みが途中で閉じない。
    #[test]
    fn placeholders_and_fences_in_the_text_do_not_break_the_prompt() {
        let findings = "%{number} %{reviewer}\n````rust\nfn a() {}\n````";
        let round = answered(findings, "```\n%{count}\n```", "直した");
        let section = history_section(&[round], REVIEW_HISTORY_LIMIT).expect("経緯");
        assert!(section.contains(&format!("`````text\n{findings}\n`````")), "{section}");
        assert!(section.contains("````text\n```\n%{count}\n```\n````"), "{section}");
    }

    #[test]
    fn a_clean_round_only_says_so() {
        let section = history_section(&[ReviewRound::lgtm("AI Review（Codex）")], REVIEW_HISTORY_LIMIT)
            .expect("経緯");
        assert!(says(&section, "fleet.ai_review_history_round_lgtm"), "{section}");
        assert!(!section.contains("````"), "{section}");
        assert!(!says(&section, "fleet.ai_review_history_undecided"), "{section}");
    }
}
