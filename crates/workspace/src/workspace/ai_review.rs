//! AI Review（FLEET-V2 §4.5）: review_ready / merge_ready の Task を、統合の前に別のモデルの AI にコードレビューさせる。
//!
//! - 入口は Task カード見出しの split button `AI Review │ ▾`（左 = 設定のまま始める・▾ = 設定のポップオーバー）
//! - 設定は repo ごとのレビュアーの一覧（`settings_core::AiReviewSetting`）。UI は先頭の 1 つ分だけ
//! - レビュー担当は同じ Task の worktree（同じ AgentPanel）に足す名前付きのスレッドで、読み取り専用の席に座る
//!   （書き込み・編集と、読むだけと判定できない shell は断る）。差分は統合先との merge-base から作業ツリーまで（コミット済み + 未コミット + 新規ファイル・necoder が取って渡す）
//! - レビューが終わったら、返事（指摘の本文と VERDICT）を Task の担当のスレッドへ自動で送る（作業中なら終わってから
//!   流れる・スレッドが無ければ立てる）。担当には「各指摘が妥当かをコードと照らして判定し、人間に説明して指示を待つ・
//!   自分からは直さない」と頼む。直させるかどうかは人間が担当に直接言う
//! - 結果（LGTM / CHANGES と指摘の件数）は台帳に `ai_review` の 1 行で残し、Captain を起こす
//! - 人が指摘を開いて聞き返したターン（follow_up）は担当へ送らず、台帳にも残さない
//!
//! 2 回目からの依頼には、前回までの経緯（指摘・担当の判定・人間の指示と担当の報告）を入れる（`ai_review_history.rs`）。
//!
//! レビュー担当のターンは Task の phase を動かさない（`notifications.rs` が名前で見分けて素通しする）。
use super::ai_review_history::{history_section, ReviewRound, REVIEW_HISTORY_LIMIT};
use crate::workspace::*;

/// レビュー担当の席の名前（[`agent_panel::SeatPolicy::id`]）。
pub(crate) const AI_REVIEW_SEAT: &str = "ai-review";
/// プロンプトに入れるパッチの上限（バイト）。超えたらファイルの切れ目で切り、残りは stat で見せる。
const REVIEW_PATCH_LIMIT: usize = 120 * 1024;
/// 指摘の有無を見分ける最後の行の頭。
const VERDICT_PREFIX: &str = "VERDICT:";
/// 台帳（task_events）の kind: AI Review の結果（payload = verdict・findings・reviewer）。
pub(crate) const AI_REVIEW_EVENT: &str = "ai_review";

/// Task ごとの AI Review の状態（起動している間だけ）。
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum AiReviewState {
    /// 差分を取っている（まだレビュー担当に送っていない）。
    Preparing,
    /// レビュー担当が読んでいる。
    Running,
    /// 指摘があった（本文）。カードに「指摘 N 件 · 開く」が出る（本文は Task の担当へもう送ってある）。
    Findings(String),
}

/// 返事の最後の行の判定。
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum ReviewVerdict {
    Lgtm,
    Changes,
}

impl ReviewVerdict {
    /// 台帳の payload の綴り（`lgtm` / `changes`）。
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            ReviewVerdict::Lgtm => "lgtm",
            ReviewVerdict::Changes => "changes",
        }
    }
}

/// ▾ で開く設定のポップオーバー（1 枚だけ）。
pub(crate) struct AiReviewPopover {
    space: SpaceId,
    repository_id: String,
    position: Point<gpui::Pixels>,
    /// 選んでいるエージェント（空 = Task と同じ）。
    agent: String,
    /// 選んでいるモデルの value_id（空 = 既定 / Task と同じ）。
    model: String,
    prompt: Entity<EditorView>,
}

/// レビュー担当のスレッドの名前の頭（全ロケール・表示言語を替えても同じスレッドとみなす）。
fn reviewer_thread_bases() -> Vec<String> {
    i18n::available_locales()
        .into_iter()
        .filter_map(|locale| i18n::translate_in(locale, "fleet.ai_review_thread"))
        .collect()
}

/// レビュー担当のスレッドの名前か（ロケール横断）: `AI Review` そのもの、または `AI Review（…）` / `AI Review (…)`。
pub(crate) fn is_reviewer_thread_name(name: &str) -> bool {
    reviewer_thread_bases().iter().any(|base| {
        name == base
            || name
                .strip_prefix(base.as_str())
                .is_some_and(|rest| rest.starts_with('（') || rest.starts_with(" ("))
    })
}

/// レビュー担当のスレッドの名前（`AI Review（Codex）`・モデルを決めていれば `AI Review（Codex · GPT-5.5）`）。
/// `model_label` は広告の表示名（無ければ value_id・空ならエージェントだけ）。
pub(crate) fn reviewer_thread_name(agent: &str, model_label: &str) -> String {
    let who = if model_label.is_empty() {
        agent.to_string()
    } else {
        format!("{agent} · {model_label}")
    };
    i18n::t!(
        "fleet.ai_review_thread_named",
        "name" => i18n::t!("fleet.ai_review_thread"),
        "who" => who
    )
}

/// 指摘の数（返事の箇条書き・番号付きの行）。数えられなくても指摘ありなら 1。
pub(crate) fn count_findings(reply: &str) -> usize {
    let count = reply
        .lines()
        .map(str::trim_start)
        .filter(|line| {
            line.starts_with("- ")
                || line.starts_with("* ")
                || line.starts_with("• ")
                || line.split_once(['.', ')']).is_some_and(|(number, rest)| {
                    !number.is_empty()
                        && number.chars().all(|character| character.is_ascii_digit())
                        && rest.starts_with(' ')
                })
        })
        .count();
    count.max(1)
}

/// レビュー担当が話すエージェントとモデル（純粋関数）。
/// - エージェントが空 → Task の担当と同じエージェント + 同じモデル
/// - モデルが空 → エージェントが担当と同じなら担当のモデル、違えばエージェントの既定（空）
pub(crate) fn resolve_reviewer_model(
    reviewer: &settings::ReviewerSetting,
    owner_agent: &str,
    owner_model: &str,
) -> (String, String) {
    let agent = if reviewer.agent.is_empty() {
        owner_agent.to_string()
    } else {
        reviewer.agent.clone()
    };
    let model = if !reviewer.model.is_empty() && !reviewer.agent.is_empty() {
        reviewer.model.clone()
    } else if agent == owner_agent {
        owner_model.to_string()
    } else {
        String::new()
    };
    (agent, model)
}

/// 返事に `VERDICT:` の行があるか（聞き返しの返事で指摘を差し替えるかの判断）。
fn has_verdict_line(reply: &str) -> bool {
    reply.lines().any(|line| line.contains(VERDICT_PREFIX))
}

/// 返事の最後の `VERDICT:` の行で指摘の有無を見分ける。無ければ指摘ありに倒す（読まずに通さない）。
pub(crate) fn parse_review_verdict(reply: &str) -> ReviewVerdict {
    let verdict = reply.lines().rev().find_map(|line| {
        let line = line
            .trim()
            .trim_matches(|character| character == '`' || character == '*');
        let index = line.find(VERDICT_PREFIX)?;
        Some(
            line[index + VERDICT_PREFIX.len()..]
                .trim()
                .to_ascii_uppercase(),
        )
    });
    match verdict {
        Some(word) if word.starts_with("LGTM") => ReviewVerdict::Lgtm,
        _ => ReviewVerdict::Changes,
    }
}

/// パッチを上限で切る（ファイルの切れ目 `diff --git` で・切れ目が無ければ文字の境目で）。切ったら `true`。
fn truncate_patch(patch: &str, limit: usize) -> (&str, bool) {
    if patch.len() <= limit {
        return (patch, false);
    }
    let mut end = limit;
    while !patch.is_char_boundary(end) {
        end -= 1;
    }
    let cut = patch[..end]
        .rfind("\ndiff --git ")
        .filter(|position| *position > 0)
        .unwrap_or(end);
    (&patch[..cut], true)
}

/// レビュー担当へ送る依頼（役割の観点・差分の範囲・返し方 + 追加の指示 + stat + パッチ）。
/// 差分と追加の指示は翻訳の差し込みに入れない（`%{…}` を含んでいても崩れないよう後ろへ足す）。
/// `history` = 前回までの経緯。空（1 回目）なら何も足さない。
#[allow(clippy::too_many_arguments)]
pub(crate) fn review_prompt(
    reviewer: &settings::ReviewerSetting,
    base: &str,
    branch: &str,
    merge_base: &str,
    stat: &str,
    patch: &str,
    history: &[ReviewRound],
    deferred: &[storage::BacklogRecord],
) -> String {
    let focus = if reviewer.role == settings::AI_REVIEW_ROLE_CODE {
        i18n::t!("fleet.ai_review_role_code_focus")
    } else {
        reviewer.role.clone()
    };
    let short_base: String = merge_base.chars().take(10).collect();
    let mut prompt = i18n::t!(
        "fleet.ai_review_prompt",
        "base" => base,
        "branch" => branch,
        "merge_base" => short_base,
        "focus" => focus
    );
    let extra = reviewer.prompt.trim();
    if !extra.is_empty() {
        prompt.push_str("\n\n");
        prompt.push_str(&i18n::t!("fleet.ai_review_extra_heading"));
        prompt.push('\n');
        prompt.push_str(extra);
    }
    if let Some(history) = history_section(history, REVIEW_HISTORY_LIMIT) {
        prompt.push_str("\n\n");
        prompt.push_str(&history);
        // 担当が範囲外と判定して置き場へ送った指摘（FLEET-V2 §4.6）。同じ指摘を繰り返させない。
        if let Some(deferred) = super::review_backlog::deferred_section(deferred) {
            prompt.push_str("\n\n");
            prompt.push_str(&deferred);
        }
        prompt.push_str("\n\n");
        prompt.push_str(&i18n::t!("fleet.ai_review_history_diff_heading"));
    }
    let (patch, truncated) = truncate_patch(patch, REVIEW_PATCH_LIMIT);
    prompt.push_str("\n\n````text\n");
    prompt.push_str(stat.trim_end());
    prompt.push_str("\n````\n\n````diff\n");
    prompt.push_str(patch.trim_end());
    prompt.push_str("\n````");
    if truncated {
        prompt.push_str("\n\n");
        prompt.push_str(&i18n::t!(
            "fleet.ai_review_truncated",
            "limit" => REVIEW_PATCH_LIMIT / 1024
        ));
    }
    prompt
}

/// レビューが終わったら Task の担当へ送る依頼（純粋関数）。指摘があれば「各指摘を判定して人間に説明し、指示を待つ・
/// 自分からは直さない」、無ければ「指摘なしを人間へ一言報告する」。レビュー担当の返事の本文は翻訳の差し込みに
/// 入れず後ろへ足す（`%{…}` を含んでいても崩れないよう）。
pub(crate) fn review_handoff_prompt(
    verdict: ReviewVerdict,
    findings: usize,
    reviewer: &str,
    reply: &str,
) -> String {
    let request = match verdict {
        ReviewVerdict::Lgtm => i18n::t!("fleet.ai_review_handoff_lgtm", "reviewer" => reviewer),
        ReviewVerdict::Changes => i18n::t!(
            "fleet.ai_review_handoff_changes",
            "reviewer" => reviewer,
            "count" => findings,
            // 範囲外の行の見出し（necoder はこの見出しの行だけを置き場へ拾う・FLEET-V2 §4.6）。
            "heading" => i18n::t!("fleet.ai_review_backlog_heading")
        ),
    };
    let reply = reply.trim();
    if reply.is_empty() {
        return request;
    }
    format!(
        "{request}\n\n{}\n\n{reply}",
        i18n::t!("fleet.ai_review_handoff_reply_heading")
    )
}

/// 台帳の `ai_review` の 1 行（ニュースと Captain の wake の本文で同じ物）。`verdict` は台帳の綴り（`lgtm` / `changes`）。
pub(crate) fn ai_review_result_line(verdict: &str, findings: usize, reviewer: &str) -> String {
    if verdict == ReviewVerdict::Lgtm.as_str() {
        i18n::t!("fleet.ai_review_line_lgtm", "reviewer" => reviewer)
    } else {
        i18n::t!(
            "fleet.ai_review_line_changes",
            "reviewer" => reviewer,
            "count" => findings
        )
    }
}

/// 読み取り専用の席の決まり（MCP は渡さない・読む / 探す / 考える / fetch だけ）。
fn reviewer_seat() -> agent_panel::SeatPolicy {
    agent_panel::SeatPolicy {
        id: AI_REVIEW_SEAT,
        mcp_servers: Vec::new(),
        allowed_tools: Vec::new(),
        denied_notice: i18n::t!("fleet.ai_review_denied"),
        violation_notice: i18n::t!("fleet.ai_review_violation"),
        read_only: true,
    }
}

/// Task の担当のスレッドか（席に座っていない・レビュー担当の名前でもない）。
pub(super) fn is_owner_thread(panel: &AgentPanel, thread: usize) -> bool {
    panel.thread_seat(thread).is_none()
        && panel
            .thread_name(thread)
            .is_some_and(|name| !is_reviewer_thread_name(&name))
}

impl Workspace {
    /// リポジトリの AI Review の設定（無ければ既定）。
    fn ai_review_setting(repository_id: &str, cx: &App) -> settings::AiReviewSetting {
        settings::get(cx)
            .ai_review
            .get(repository_id)
            .cloned()
            .unwrap_or_default()
    }

    /// 左ボタン: 設定のまま AI Review を始める。差分を背景で取り、レビュー担当のスレッドへ送る。
    pub(crate) fn start_ai_review(&mut self, space: SpaceId, cx: &mut Context<Self>) {
        let Some(index) = self.session_index_for_space(&space) else {
            return;
        };
        let accent = self.accent();
        if matches!(
            self.chrome.ai_reviews.get(&space),
            Some(AiReviewState::Preparing | AiReviewState::Running)
        ) {
            self.push_toast(i18n::t!("fleet.ai_review_busy").into(), accent, cx);
            return;
        }
        let slot = &self.project_sessions.projects[index];
        let Some(branch) = slot.branch.clone().or_else(|| slot.worktree_branch.clone()) else {
            self.push_toast(i18n::t!("fleet.ai_review_no_branch").into(), accent, cx);
            return;
        };
        let repository_id = slot.repository_key().to_string();
        let host = slot.worktree.host().clone();
        let root = slot.worktree.root().to_path_buf();
        // 統合先は「衝突を確かめる」と同じ選び方（メインの作業ツリーを優先・O21）。
        let base = self
            .integration_slot_for(&repository_id)
            .and_then(|integration| self.project_sessions.projects.get(integration))
            .and_then(|integration| integration.branch.clone())
            .unwrap_or_else(|| "main".to_string());
        let reviewer = Self::ai_review_setting(&repository_id, cx).reviewer();
        self.chrome
            .ai_reviews
            .insert(space.clone(), AiReviewState::Preparing);
        // 押した時から統合・アーカイブまでは往復中（Captain の道具を断り、review_ready と結果で起こさない・§4.6）。
        // 差分を取る間（remote では数秒）に Captain が別のレビューを起こさないよう、送れる前から始める。
        self.start_ai_review_loop(&space);
        // 差分を取り始めた時の作業の世代。依頼を送れた時に、このレビューが見た世代として覚える。
        let epoch = self.task_work_epoch(&space);
        cx.notify();
        cx.spawn(async move |workspace, cx| {
            let fetch_branch = branch.clone();
            let fetch_base = base.clone();
            let result = cx
                .background_executor()
                .spawn(async move {
                    // 分岐点は作業ツリーが今いるコミット（HEAD）から取る。差分はそこから作業ツリーまで
                    // （コミット済み + 未コミット + 新規ファイル）。
                    let merge_base = project::review::git_merge_base_on(
                        host.as_ref(),
                        &root,
                        &fetch_base,
                        "HEAD",
                    )
                    .ok_or_else(|| {
                        anyhow::anyhow!("git merge-base {fetch_base} HEAD ({fetch_branch})")
                    })?;
                    let (stat, patch) =
                        project::review::git_worktree_diff_on(host.as_ref(), &root, &merge_base)?;
                    anyhow::Ok((merge_base, stat, patch))
                })
                .await;
            // Err = 待っている間に窓が閉じた（送る先が無い）。
            if let Err(error) = workspace.update(cx, |workspace, cx| {
                workspace.send_ai_review(space, epoch, &reviewer, &base, &branch, result, cx);
            }) {
                eprintln!("AI Review: 差分を取った後に窓が無い: {error:#}");
            }
        })
        .detach();
    }

    /// 差分が取れたら、レビュー担当のスレッドを用意して依頼を送る。
    fn send_ai_review(
        &mut self,
        space: SpaceId,
        epoch: u64,
        reviewer: &settings::ReviewerSetting,
        base: &str,
        branch: &str,
        diff: anyhow::Result<(String, String, String)>,
        cx: &mut Context<Self>,
    ) {
        let accent = self.accent();
        let (merge_base, stat, patch) = match diff {
            Ok(diff) => diff,
            Err(error) => {
                self.chrome.ai_reviews.remove(&space);
                self.push_toast(
                    SharedString::from(
                        i18n::t!("fleet.ai_review_diff_failed", "error" => format!("{error:#}")),
                    ),
                    accent,
                    cx,
                );
                return;
            }
        };
        if patch.trim().is_empty() {
            self.chrome.ai_reviews.remove(&space);
            self.push_toast(i18n::t!("fleet.ai_review_empty_diff").into(), accent, cx);
            return;
        }
        let Some(index) = self.session_index_for_space(&space) else {
            self.chrome.ai_reviews.remove(&space);
            return;
        };
        let (owner_agent, owner_model) = self
            .task_owner_thread(index, cx)
            .map(|(panel, thread)| {
                let read = panel.read(cx);
                (
                    read.thread_agent(thread)
                        .map(|agent| agent.to_string())
                        .unwrap_or_default(),
                    read.thread_model(thread)
                        .map(|model| model.to_string())
                        .unwrap_or_default(),
                )
            })
            .unwrap_or_default();
        let owner_agent = if owner_agent.is_empty() {
            agent_panel::default_agent_name(cx).to_string()
        } else {
            owner_agent
        };
        let (agent, model) = resolve_reviewer_model(reviewer, &owner_agent, &owner_model);
        let history = self.ai_review_rounds(&space);
        // 前に置き場へ書けなかった範囲外の行を、保存済みの判定から取り込み直す（同じ要点は重ならない・FLEET-V2 §4.6）。
        let judgements: Vec<String> = history
            .iter()
            .filter_map(|round| round.judgement().map(str::to_string))
            .collect();
        self.note_review_backlog(index, &judgements, cx);
        let deferred = self.task_review_backlog(&space);
        let prompt = review_prompt(
            reviewer,
            base,
            branch,
            &merge_base,
            &stat,
            &patch,
            &history,
            &deferred,
        );
        let Some(panel) = self.project_sessions.sessions[index]
            .fleet_agents
            .first()
            .cloned()
        else {
            self.chrome.ai_reviews.remove(&space);
            return;
        };
        let sent = panel.update(cx, |panel, cx| {
            // モデルは広告の表示名で名前に出す（在庫に無ければ value_id のまま）。
            let model_label = panel
                .model_choices_for_agent(&agent, cx)
                .into_iter()
                .find(|(value, _)| value.as_ref() == model)
                .map_or_else(|| model.clone(), |(_, label)| label.to_string());
            let name = reviewer_thread_name(&agent, &model_label);
            // 2 回目からは同じスレッド（席に座っている物・再起動の後は名前で）を使い、名前を付け直す。
            let existing = panel.seat_thread(AI_REVIEW_SEAT).or_else(|| {
                (0..panel.thread_count()).find(|thread| {
                    panel
                        .thread_name(*thread)
                        .is_some_and(|known| is_reviewer_thread_name(&known))
                })
            });
            let thread = match existing {
                Some(thread) => thread,
                None => panel.ensure_named_thread_quietly(&name, &[], &agent, cx),
            };
            if panel.thread_busy(thread) {
                return None;
            }
            panel.set_thread_name(thread, &name, cx);
            // 毎回新しい会話で読む（前のレビューを引きずらない）。会話の無いスレッドでは区切りだけが残る。
            panel.rotate_thread_session(thread, i18n::t!("fleet.ai_review_divider"), cx);
            panel.set_thread_agent_and_model(thread, &agent, &model, cx);
            // エージェントを替えた後に席を付け直す（権限モードは席が決める・同じ決まりだと付け直さないので外してから）。
            panel.clear_seat(thread, cx);
            panel.assign_seat(thread, reviewer_seat(), cx);
            panel.send_user_prompt_to(thread, prompt, cx).then_some(name)
        });
        let Some(reviewer_name) = sent else {
            self.chrome.ai_reviews.remove(&space);
            self.push_toast(i18n::t!("fleet.ai_review_busy").into(), accent, cx);
            return;
        };
        // 開始を台帳に残す（Captain は起こさない・次の wake と `fleet events` で読める・§4.6）。
        self.record_ai_review_started(&space, &reviewer_name, cx);
        // 送れなかった（担当が手一杯など）時は覚えない — 前のレビューの結果を新しい世代で数えないため。
        self.chrome.ai_review_epochs.insert(space.clone(), epoch);
        self.chrome.ai_reviews.insert(space, AiReviewState::Running);
        self.push_toast(
            SharedString::from(i18n::t!("fleet.ai_review_started", "agent" => agent)),
            accent,
            cx,
        );
        cx.notify();
    }

    /// レビュー担当のターンが終わった時の返事を控える（すぐ後に [`Self::finish_ai_review`] が取り出す）。
    /// 途中で文が差し込まれていたら、その前後の返事をつなぐ。
    pub(crate) fn note_ai_review_reply(
        &mut self,
        session_index: usize,
        panel: &Entity<AgentPanel>,
        thread_id: &str,
        exchanges: &[agent_panel::TurnExchange],
        cx: &App,
    ) {
        let read = panel.read(cx);
        let is_reviewer = read
            .thread_position(thread_id)
            .is_some_and(|thread| read.seat_thread(AI_REVIEW_SEAT) == Some(thread));
        let Some(slot) = self.project_sessions.projects.get(session_index) else {
            return;
        };
        if is_reviewer {
            let replies: Vec<&str> = exchanges
                .iter()
                .map(|exchange| exchange.reply.as_str())
                .filter(|reply| !reply.is_empty())
                .collect();
            self.chrome
                .ai_review_replies
                .insert(slot.task_space.id.clone(), replies.join("\n\n"));
        }
    }

    /// レビュー担当のターンが終わった / 失敗した（`notifications.rs` から）。Task の phase は動かさない。
    /// `failure` = 失敗の文（`None` = ターンが終わった・`completed` が偽なら止められた）。
    pub(crate) fn finish_ai_review(
        &mut self,
        session_index: usize,
        panel: &Entity<AgentPanel>,
        completed: bool,
        failure: Option<&str>,
        cx: &mut Context<Self>,
    ) {
        let Some(space) = self
            .project_sessions
            .projects
            .get(session_index)
            .map(|slot| slot.task_space.id.clone())
        else {
            return;
        };
        let noted_reply = self.chrome.ai_review_replies.remove(&space);
        let accent = self.accent();
        // necoder が頼んだレビューのターンか、人が指摘を開いて聞き返したターンか。聞き返しは今の指摘を消さない
        // （`VERDICT:` の行で答え直した時だけ差し替える）。
        let follow_up = !matches!(
            self.chrome.ai_reviews.get(&space),
            Some(AiReviewState::Preparing | AiReviewState::Running)
        );
        if follow_up && (failure.is_some() || !completed) {
            return;
        }
        if let Some(message) = failure {
            self.chrome.ai_reviews.remove(&space);
            self.push_toast(
                SharedString::from(i18n::t!("fleet.ai_review_failed", "error" => message)),
                accent,
                cx,
            );
            return;
        }
        if !completed {
            self.chrome.ai_reviews.remove(&space);
            self.push_toast(i18n::t!("fleet.ai_review_stopped").into(), accent, cx);
            return;
        }
        let (reviewer, reply) = {
            let read = panel.read(cx);
            let thread = read.seat_thread(AI_REVIEW_SEAT);
            (
                thread
                    .and_then(|thread| read.thread_name(thread))
                    .map(|name| name.to_string())
                    .unwrap_or_else(|| i18n::t!("fleet.ai_review_thread")),
                noted_reply
                    .or_else(|| read.last_agent_reply(thread?))
                    .unwrap_or_default(),
            )
        };
        self.conclude_ai_review(session_index, space, follow_up, &reviewer, reply, cx);
    }

    /// レビュー担当の返事を見分けて片付ける。necoder が頼んだレビュー（`follow_up` が偽）なら、結果を台帳に 1 行残して
    /// Captain を起こし、返事を Task の担当へ判定を頼む文面つきで送る。聞き返しのターンは `VERDICT:` の行があれば
    /// カードの指摘を差し替えるだけ（担当へは送らない・台帳にも残さない）。
    fn conclude_ai_review(
        &mut self,
        session_index: usize,
        space: SpaceId,
        follow_up: bool,
        reviewer: &str,
        reply: String,
        cx: &mut Context<Self>,
    ) {
        if follow_up && !has_verdict_line(&reply) {
            return;
        }
        // 判定の行まで返した時だけ「見終えた」と数える（モデルが使えない警告だけの返事などは数えない）。
        // 数えるのはレビューを始めた時の世代 — その後に作業へ戻っていれば、今の変更はまだ見ていない。
        if has_verdict_line(&reply) {
            if let Some(epoch) = self.chrome.ai_review_epochs.get(&space).copied() {
                self.chrome.ai_reviewed.insert(space.clone(), epoch);
            }
        }
        let verdict = parse_review_verdict(&reply);
        let findings = match verdict {
            ReviewVerdict::Lgtm => 0,
            ReviewVerdict::Changes => count_findings(&reply),
        };
        match verdict {
            ReviewVerdict::Lgtm => {
                self.chrome.ai_reviews.remove(&space);
            }
            ReviewVerdict::Changes => {
                self.chrome
                    .ai_reviews
                    .insert(space.clone(), AiReviewState::Findings(reply.clone()));
            }
        }
        let accent = self.accent();
        if follow_up {
            let toast = match verdict {
                ReviewVerdict::Lgtm => i18n::t!("fleet.ai_review_clean"),
                ReviewVerdict::Changes => {
                    i18n::t!("fleet.ai_review_findings_updated", "count" => findings)
                }
            };
            self.push_toast(toast.into(), accent, cx);
            cx.notify();
            return;
        }
        self.record_ai_review_result(session_index, verdict, findings, reviewer, cx);
        let prompt = review_handoff_prompt(verdict, findings, reviewer, &reply);
        let owner = self.hand_ai_review_to_owner(session_index, prompt.clone(), cx);
        // 次の AI Review へ渡す経緯。判定の行の無い返事（モデルが使えない警告だけ等）はレビューに数えない。
        let round = has_verdict_line(&reply).then(|| match verdict {
            ReviewVerdict::Lgtm => ReviewRound::lgtm(reviewer),
            ReviewVerdict::Changes => ReviewRound::changes(reviewer, reply.trim(), owner),
        });
        self.record_ai_review_round(&space, round, prompt);
        let toast = match verdict {
            ReviewVerdict::Lgtm => i18n::t!("fleet.ai_review_clean_sent"),
            ReviewVerdict::Changes => i18n::t!("fleet.ai_review_findings_sent", "count" => findings),
        };
        self.push_toast(toast.into(), accent, cx);
        cx.notify();
    }

    /// レビューの結果を Task の担当のスレッドへ送る（人間の発話の形・作業中なら終わってから流れる・
    /// スレッドが無ければ立てる）。表示中のタブは奪わない。人の発話ではないので台帳の `human_send` にはしない
    /// （`notifications.rs` が `chrome.ai_review_handoffs` で見分ける）。返すのは送った先のスレッドの永続 id。
    fn hand_ai_review_to_owner(
        &mut self,
        index: usize,
        prompt: String,
        cx: &mut Context<Self>,
    ) -> Option<String> {
        let space = self.project_sessions.projects.get(index).map(|slot| slot.task_space.id.clone());
        let mut owner = None;
        // 担当は記録で決める（選択中のタブではない・FLEET-V2 §4.6）。
        let sent = match self.task_owner_thread(index, cx) {
            Some((panel, thread)) => {
                owner = panel.read(cx).thread_id(thread);
                self.chrome.ai_review_handoffs.insert(prompt.clone());
                // 担当が空いていればこの頼みでターンが始まる — そのターンは作業の世代に数えない（判定と説明だけ）。
                let starts_now = !panel.read(cx).thread_busy(thread);
                if let Some(space) = space.clone().filter(|_| starts_now) {
                    self.chrome.ai_review_handoff_turns.insert(space);
                }
                let sent = panel.update(cx, |panel, cx| {
                    panel.send_user_prompt_to(thread, prompt.clone(), cx)
                });
                if !sent {
                    self.chrome.ai_review_handoffs.remove(&prompt);
                    if let Some(space) = space.as_ref() {
                        self.chrome.ai_review_handoff_turns.remove(space);
                    }
                }
                sent
            }
            None => false,
        };
        if !sent {
            // 担当が無い（閉じられた）: necoder が起こし、それを新しい担当にする。
            let spawned = self.spawn_task_owner(index, None, Some(prompt), cx);
            owner = spawned
                .get("thread_index")
                .and_then(serde_json::Value::as_u64)
                .and_then(|thread| usize::try_from(thread).ok())
                .and_then(|thread| {
                    self.project_sessions.sessions[index].fleet_agents[0]
                        .read(cx)
                        .thread_id(thread)
                });
        }
        owner.map(|owner| owner.to_string())
    }

    /// AI Review の結果を台帳（`ai_review`）に 1 行残し、ニュースに載せ、書けたら Captain を起こす。
    fn record_ai_review_result(
        &mut self,
        index: usize,
        verdict: ReviewVerdict,
        findings: usize,
        reviewer: &str,
        cx: &mut Context<Self>,
    ) {
        let Some(slot) = self.project_sessions.projects.get(index) else {
            return;
        };
        let id = slot.task_space.id.0.clone();
        let repository = slot.repository_key().to_string();
        let (color, title) = (slot.color, slot.task_space.title.clone());
        let line = ai_review_result_line(verdict.as_str(), findings, reviewer);
        self.push_news(
            NewsKind::Digest,
            color,
            title,
            line.into(),
            Some(SpaceId(id.clone())),
        );
        let Some(storage) = self.persistence.storage.clone() else {
            // DB の無い窓: 回数は起動している間だけ数える。
            if let Some(count) = self
                .chrome
                .ai_review_round_counts
                .entry(SpaceId(id))
                .or_insert(Some(0))
            {
                *count += 1;
            }
            return;
        };
        // 「N 回目」は台帳に書き終えるまで出さない（先に描くと、新しい指摘に前の回数が付く）。
        self.chrome
            .ai_review_round_counts
            .insert(SpaceId(id.clone()), None);
        let payload = serde_json::json!({
            "verdict": verdict.as_str(),
            "findings": findings,
            "reviewer": reviewer,
        })
        .to_string();
        let task_id = id.clone();
        #[cfg(test)]
        let fail_write = self.chrome.fail_ai_review_ledger_writes;
        #[cfg(not(test))]
        let fail_write = false;
        cx.spawn(async move |workspace, cx| {
            let written = cx
                .background_executor()
                .spawn(async move {
                    if fail_write {
                        anyhow::bail!("試験: 台帳に書けない");
                    }
                    storage.append_task_event(&id, AI_REVIEW_EVENT, &payload)
                })
                .await;
            // 書けなければ「N 回目」は出さないまま（台帳を読み直すと、今の指摘に前の回数が付く）。
            // 次の AI Review の結果か再起動で読み直す。
            if let Err(error) = written {
                eprintln!("AI Review の結果を台帳に書けない: {error:#}");
                return;
            }
            // 書けてから起こす（先に起こすと未読に入らない）。「N 回目」は台帳を読み直す（足し算にしない —
            // 書いた後・ここより前の描画で読んでいれば二重に数える）。Err = 窓が閉じた（起こす先が無い）。
            if let Err(error) = workspace.update(cx, |workspace, cx| {
                workspace
                    .chrome
                    .ai_review_round_counts
                    .remove(&SpaceId(task_id));
                cx.notify();
                workspace.request_captain_wake(&repository, cx);
            }) {
                eprintln!("AI Review の結果の後に窓が無い: {error:#}");
            }
        })
        .detach();
    }

    /// 「指摘 N 件 · 開く」: レビュー担当のスレッドを前面に出す（指摘の全文はそのスレッドの会話に残っていて、そこで
    /// 聞き返せる）。幅の足りないカードではサイドペインが会話を覆うので閉じる。
    pub(crate) fn open_ai_review_thread(&mut self, space: SpaceId, cx: &mut Context<Self>) {
        let Some(index) = self.session_index_for_space(&space) else {
            return;
        };
        let found = self.project_sessions.sessions[index]
            .fleet_agents
            .iter()
            .find_map(|panel| {
                let read = panel.read(cx);
                let thread = read.seat_thread(AI_REVIEW_SEAT).or_else(|| {
                    (0..read.thread_count()).find(|thread| {
                        read.thread_name(*thread)
                            .is_some_and(|name| is_reviewer_thread_name(&name))
                    })
                })?;
                Some((panel.clone(), thread))
            });
        let Some((panel, thread)) = found else {
            return;
        };
        self.project_sessions.sessions[index].agent_panel = panel.clone();
        panel.update(cx, |panel, cx| panel.focus_thread(thread, cx));
        if !self.stage_card_is_wide() {
            self.set_stage_side(index, None, cx);
        }
        cx.notify();
    }

    /// ▾: 設定のポップオーバーを開く（今の設定で埋める）。会話の最後の ▾ はパネルのイベントで来て窓が無いので、
    /// 入力欄へのフォーカスは次の描画で渡す。
    pub(crate) fn open_ai_review_popover(
        &mut self,
        space: SpaceId,
        position: Point<gpui::Pixels>,
        cx: &mut Context<Self>,
    ) {
        let Some(index) = self.session_index_for_space(&space) else {
            return;
        };
        let repository_id = self.project_sessions.projects[index]
            .repository_key()
            .to_string();
        let reviewer = Self::ai_review_setting(&repository_id, cx).reviewer();
        let prompt = cx.new(|cx| EditorView::plain(self.theme.clone(), self.accent(), false, cx));
        prompt.update(cx, |editor, cx| editor.set_plain_text(&reviewer.prompt, cx));
        cx.subscribe(&prompt, |this, _, event, cx| {
            if matches!(event, ComposerEvent::Submit) {
                this.save_ai_review_popover(false, cx);
            }
            cx.notify();
        })
        .detach();
        self.chrome.focus_next_frame = Some(prompt.read(cx).focus_handle(cx));
        self.chrome.ai_review_popover = Some(AiReviewPopover {
            space,
            repository_id,
            position,
            agent: reviewer.agent,
            model: reviewer.model,
            prompt,
        });
        cx.notify();
    }

    pub(crate) fn close_ai_review_popover(&mut self, cx: &mut Context<Self>) {
        if self.chrome.ai_review_popover.take().is_some() {
            cx.notify();
        }
    }

    fn set_ai_review_draft(
        &mut self,
        agent: Option<String>,
        model: String,
        cx: &mut Context<Self>,
    ) {
        if let Some(popover) = self.chrome.ai_review_popover.as_mut() {
            if let Some(agent) = agent {
                popover.agent = agent;
            }
            popover.model = model;
            cx.notify();
        }
    }

    /// ポップオーバーの中身を repo の設定へ書く（先頭のレビュアーだけを差し替える）。`start` なら続けて始める。
    fn save_ai_review_popover(&mut self, start: bool, cx: &mut Context<Self>) {
        let Some(popover) = self.chrome.ai_review_popover.take() else {
            return;
        };
        let current = Self::ai_review_setting(&popover.repository_id, cx);
        let reviewer = settings::ReviewerSetting {
            agent: popover.agent.clone(),
            // 「Task と同じ」の間はモデルを持たない（担当のモデルに従う）。
            model: if popover.agent.is_empty() {
                String::new()
            } else {
                popover.model.clone()
            },
            prompt: popover.prompt.read(cx).plain_text().trim().to_string(),
            ..current.reviewer()
        };
        let setting = current.with_first_reviewer(reviewer);
        let accent = self.accent();
        if let Err(error) = settings::set_ai_review(cx, &popover.repository_id, &setting) {
            self.push_toast(
                SharedString::from(
                    i18n::t!("fleet.ai_review_save_failed", "error" => format!("{error:#}")),
                ),
                accent,
                cx,
            );
            cx.notify();
            return;
        }
        if start {
            self.start_ai_review(popover.space, cx);
        } else {
            self.push_toast(i18n::t!("fleet.ai_review_saved").into(), accent, cx);
        }
        cx.notify();
    }

    /// カードの AI Review をオレンジで目立たせるか。review_ready は常に（ターンが終わった直後の次の一手）。
    /// merge_ready は AI Review がまだ判定を返していない時だけ — 「衝突を確かめる」で review_ready から
    /// merge_ready に進んでも、まだ見ていなければ目立ったまま。見終えたら控えめに戻す（次へ = 統合が主役）。
    /// それ以外の phase（integrated など）はボタン自体を出さない。
    pub(super) fn ai_review_emphasized(&self, space: &SpaceId, phase: TaskPhase) -> bool {
        match phase {
            TaskPhase::ReviewReady => true,
            TaskPhase::MergeReady => {
                self.chrome.ai_reviewed.get(space).copied() != Some(self.task_work_epoch(space))
            }
            _ => false,
        }
    }

    /// Task の担当のターンが始まった（レビュー担当は除く・`notifications.rs`）。コードが変わり得るので作業の世代を
    /// 進める — 走っている途中のレビューの結果が後から届いても、古い世代として数えない。ただし AI Review の結果を
    /// 渡しただけのターン（判定と説明だけ）は数えない。
    pub(crate) fn note_task_turn_started(&mut self, session_index: usize) {
        let Some(space) = self
            .project_sessions
            .projects
            .get(session_index)
            .filter(|slot| !slot.task_space.is_integration())
            .map(|slot| slot.task_space.id.clone())
        else {
            return;
        };
        if self.chrome.ai_review_handoff_turns.remove(&space) {
            return;
        }
        *self.chrome.task_work_epochs.entry(space).or_default() += 1;
    }

    /// Task の今の作業の世代（担当のターンが始まるたびに進む）。
    pub(super) fn task_work_epoch(&self, space: &SpaceId) -> u64 {
        self.chrome.task_work_epochs.get(space).copied().unwrap_or(0)
    }

    /// `AI Review │ ▾`（+ 指摘があれば「指摘 N 件 · 開く」）の今の内容。カードの見出しと会話の最後が同じ物を描く。
    /// 目立たせる（オレンジの面）かは [`Self::ai_review_emphasized`]。
    pub(super) fn ai_review_button(
        &self,
        space: &SpaceId,
        phase: TaskPhase,
    ) -> agent_panel::ReviewButton {
        let state = self.chrome.ai_reviews.get(space);
        let running = matches!(
            state,
            Some(AiReviewState::Preparing | AiReviewState::Running)
        );
        let label = if running {
            i18n::t!("fleet.ai_review_running")
        } else {
            i18n::t!("fleet.ai_review")
        };
        // 走っている間は出さない（終わった回数なので、走っている回より 1 つ少なく読めてしまう）。
        let round = self
            .chrome
            .ai_review_round_counts
            .get(space)
            .copied()
            .flatten()
            .filter(|count| *count > 0 && !running)
            .map(|count| SharedString::from(i18n::t!("fleet.ai_review_round", "count" => count)));
        let findings = match state {
            Some(AiReviewState::Findings(reply)) => Some(SharedString::from(
                i18n::t!("fleet.ai_review_open", "count" => count_findings(reply)),
            )),
            _ => None,
        };
        agent_panel::ReviewButton {
            label: label.into(),
            running,
            emphasized: self.ai_review_emphasized(space, phase),
            menu_tip: i18n::t!("fleet.ai_review_settings_title").into(),
            round,
            findings,
        }
    }

    /// review_ready / merge_ready の Task のうち、AI Review の回数をまだ読んでいない物を台帳から読む（描画の前・
    /// Task ごとに 1 回。台帳に書いた後は [`Self::record_ai_review_result`] が外して読み直させる）。
    pub(crate) fn load_ai_review_round_counts(&mut self) {
        let missing: Vec<SpaceId> = self
            .project_sessions
            .projects
            .iter()
            .filter(|slot| {
                !slot.task_space.is_integration()
                    && matches!(
                        slot.task_space.phase,
                        TaskPhase::ReviewReady | TaskPhase::MergeReady
                    )
                    && !self.chrome.ai_review_round_counts.contains_key(&slot.task_space.id)
            })
            .map(|slot| slot.task_space.id.clone())
            .collect();
        for space in missing {
            let count = match self.persistence.storage.as_ref() {
                Some(storage) => match storage.count_task_events(space.as_str(), AI_REVIEW_EVENT) {
                    Ok(count) => Some(count),
                    Err(error) => {
                        eprintln!("AI Review の回数を台帳から読めない: {error:#}");
                        None
                    }
                },
                None => Some(0),
            };
            self.chrome.ai_review_round_counts.insert(space, count);
        }
    }

    /// ▾ の設定のポップオーバー（UI-SPEC の Task カード・FLEET-V2 §4.5）。外側を押すと保存せずに閉じる。
    pub(crate) fn render_ai_review_popover(
        &self,
        cx: &mut Context<Self>,
    ) -> Option<gpui::AnyElement> {
        let popover = self.chrome.ai_review_popover.as_ref()?;
        let index = self.session_index_for_space(&popover.space)?;
        let theme = &self.theme;
        let (bg1, bg2, bg3, border, fg0, fg1, fg2) = (
            theme.bg1,
            theme.bg2,
            theme.bg3,
            theme.border,
            theme.fg0,
            theme.fg1,
            theme.fg2,
        );
        let chip = move |id: (&'static str, usize), label: SharedString, selected: bool| {
            div()
                .id(id)
                .flex_none()
                .px(px(7.))
                .py(px(2.))
                .rounded(px(4.))
                .border_1()
                .border_color(if selected { fg1 } else { border })
                .text_size(px(10.5))
                .text_color(if selected { fg0 } else { fg2 })
                .whitespace_nowrap()
                .cursor_pointer()
                .hover(move |style| style.bg(bg3))
                .child(label)
        };
        let heading = move |text: String| {
            div()
                .pt(px(6.))
                .text_size(px(10.))
                .text_color(fg2)
                .child(SharedString::from(text))
        };
        // エージェント: Task と同じ + 使うエージェント。
        let same_as_task = popover.agent.is_empty();
        let mut agents = div().flex().flex_wrap().gap(px(4.)).child(
            chip(
                ("ai-review-agent-same", 0),
                i18n::t!("fleet.ai_review_same_as_task").into(),
                same_as_task,
            )
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    this.set_ai_review_draft(Some(String::new()), String::new(), cx);
                }),
            ),
        );
        let mut labels = settings::selectable_agent_labels(cx);
        if !popover.agent.is_empty() && !labels.iter().any(|label| label.as_ref() == popover.agent)
        {
            labels.insert(0, SharedString::from(popover.agent.clone()));
        }
        for (position, label) in labels.into_iter().enumerate() {
            let selected = label.as_ref() == popover.agent;
            let value = label.to_string();
            agents = agents.child(
                chip(("ai-review-agent", position), label, selected).on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, _, _, cx| {
                        this.set_ai_review_draft(Some(value.clone()), String::new(), cx);
                    }),
                ),
            );
        }
        // モデル: Task と同じなら担当のモデル。選んだエージェントなら 既定 + 広告の在庫。
        let models = if same_as_task {
            div()
                .text_size(px(10.5))
                .text_color(fg2)
                .child(SharedString::from(i18n::t!(
                    "fleet.ai_review_model_same_note"
                )))
        } else {
            let choices = self.project_sessions.sessions[index]
                .fleet_agents
                .first()
                .map(|panel| panel.read(cx).model_choices_for_agent(&popover.agent, cx))
                .unwrap_or_default();
            let mut row = div().flex().flex_wrap().gap(px(4.)).child(
                chip(
                    ("ai-review-model-default", 0),
                    i18n::t!("fleet.ai_review_model_default").into(),
                    popover.model.is_empty(),
                )
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _, _, cx| {
                        this.set_ai_review_draft(None, String::new(), cx);
                    }),
                ),
            );
            let known = choices
                .iter()
                .any(|(value, _)| value.as_ref() == popover.model);
            if !popover.model.is_empty() && !known {
                // 保存した value_id が今の在庫に無い（接続前）: 消えて見えないよう、そのまま出す。
                row = row.child(chip(
                    ("ai-review-model-saved", 0),
                    SharedString::from(popover.model.clone()),
                    true,
                ));
            }
            for (position, (value, label)) in choices.into_iter().enumerate() {
                let selected = value.as_ref() == popover.model;
                let value = value.to_string();
                row = row.child(
                    chip(("ai-review-model", position), label, selected).on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, _, _, cx| {
                            this.set_ai_review_draft(None, value.clone(), cx);
                        }),
                    ),
                );
            }
            let mut column = div().flex().flex_col().gap(px(4.)).child(row);
            if !known && popover.model.is_empty() {
                column = column.child(div().text_size(px(10.)).text_color(fg2).child(
                    SharedString::from(i18n::t!("fleet.ai_review_models_unknown")),
                ));
            }
            column
        };
        let button = move |id: &'static str, label: String| {
            div()
                .id(id)
                .flex_none()
                .px(px(10.))
                .py(px(3.))
                .rounded(px(5.))
                .border_1()
                .border_color(border)
                .text_size(px(11.))
                .text_color(fg1)
                .cursor_pointer()
                .hover(move |style| style.bg(bg3).text_color(fg0))
                .child(SharedString::from(label))
        };
        let left = (popover.position.x - px(290.)).max(px(8.));
        let card = div()
            .id("ai-review-popover")
            .debug_selector(|| "ai-review-popover".to_string())
            .w(px(300.))
            .flex()
            .flex_col()
            .gap(px(4.))
            .p(px(10.))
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
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_mouse_down(MouseButton::Right, |_, _, cx| cx.stop_propagation())
            .child(
                div()
                    .text_size(px(9.5))
                    .font_weight(FontWeight::BOLD)
                    .text_color(fg2)
                    .child(SharedString::from(i18n::t!(
                        "fleet.ai_review_settings_title"
                    ))),
            )
            .child(
                div()
                    .text_size(px(11.))
                    .text_color(fg1)
                    .child(SharedString::from(i18n::t!("fleet.ai_review_role_code"))),
            )
            .child(heading(i18n::t!("fleet.ai_review_agent")))
            .child(agents)
            .child(heading(i18n::t!("fleet.ai_review_model")))
            .child(models)
            .child(heading(i18n::t!("fleet.ai_review_extra")))
            .child(
                div()
                    .h(px(64.))
                    .px(px(6.))
                    .py(px(4.))
                    .bg(bg1)
                    .border_1()
                    .border_color(border)
                    .rounded(px(5.))
                    .text_size(px(12.))
                    .overflow_hidden()
                    .child(popover.prompt.clone()),
            )
            .child(
                div()
                    .pt(px(6.))
                    .flex()
                    .justify_end()
                    .gap(px(6.))
                    .child(
                        button("ai-review-save", i18n::t!("fleet.ai_review_save")).on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|this, _, _, cx| this.save_ai_review_popover(false, cx)),
                        ),
                    )
                    .child(
                        button(
                            "ai-review-save-start",
                            i18n::t!("fleet.ai_review_save_start"),
                        )
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|this, _, _, cx| this.save_ai_review_popover(true, cx)),
                        ),
                    ),
            );
        Some(
            div()
                .absolute()
                .top_0()
                .left_0()
                .size_full()
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _, _, cx| this.close_ai_review_popover(cx)),
                )
                .on_mouse_down(
                    MouseButton::Right,
                    cx.listener(|this, _, _, cx| this.close_ai_review_popover(cx)),
                )
                // 会話の最後（窓の下の方）の ▾ から開いても、窓の中に収める。
                .child(
                    gpui::anchored()
                        .position(point(left, popover.position.y + px(10.)))
                        .snap_to_window_with_margin(px(8.))
                        .child(card),
                )
                .into_any_element(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reviewer(agent: &str, model: &str) -> settings::ReviewerSetting {
        settings::ReviewerSetting {
            agent: agent.to_string(),
            model: model.to_string(),
            ..settings::ReviewerSetting::default()
        }
    }

    /// 未設定 = Task の担当と同じエージェント + モデル。
    #[test]
    fn an_unset_reviewer_uses_the_task_owners_agent_and_model() {
        assert_eq!(
            resolve_reviewer_model(&reviewer("", ""), "Claude Code", "opus"),
            ("Claude Code".to_string(), "opus".to_string())
        );
        // エージェントが空ならモデルの記憶も使わない（担当のモデルに従う）。
        assert_eq!(
            resolve_reviewer_model(&reviewer("", "sonnet"), "Claude Code", "opus"),
            ("Claude Code".to_string(), "opus".to_string())
        );
    }

    /// エージェントを選んでモデルが空 = 担当と同じエージェントなら担当のモデル、違えば既定。
    #[test]
    fn a_chosen_agent_without_a_model_falls_back_sensibly() {
        assert_eq!(
            resolve_reviewer_model(&reviewer("Claude Code", ""), "Claude Code", "opus"),
            ("Claude Code".to_string(), "opus".to_string())
        );
        assert_eq!(
            resolve_reviewer_model(&reviewer("Codex", ""), "Claude Code", "opus"),
            ("Codex".to_string(), String::new())
        );
        assert_eq!(
            resolve_reviewer_model(&reviewer("Codex", "gpt-5.5"), "Claude Code", "opus"),
            ("Codex".to_string(), "gpt-5.5".to_string())
        );
    }

    #[test]
    fn the_verdict_line_decides_whether_there_are_findings() {
        assert_eq!(
            parse_review_verdict("問題なし\n\nVERDICT: LGTM"),
            ReviewVerdict::Lgtm
        );
        assert_eq!(
            parse_review_verdict("- a.rs:3 境界\n**VERDICT: CHANGES**\n"),
            ReviewVerdict::Changes
        );
        assert_eq!(parse_review_verdict("`VERDICT: lgtm`"), ReviewVerdict::Lgtm);
        // 行が無ければ指摘ありに倒す（読まずに通さない）。
        assert_eq!(parse_review_verdict("よさそうです"), ReviewVerdict::Changes);
        assert_eq!(parse_review_verdict(""), ReviewVerdict::Changes);
        // 最後の行が勝つ（本文中の例示に引っ張られない）。
        assert_eq!(
            parse_review_verdict("`VERDICT: LGTM` と書く決まり\n- 直す点\nVERDICT: CHANGES"),
            ReviewVerdict::Changes
        );
    }

    /// 差分はファイルの切れ目で切り、範囲（merge-base とブランチ）と返し方を伝える。追加の指示は後ろへ足す。
    #[test]
    fn the_review_prompt_carries_the_range_and_cuts_big_patches_at_file_boundaries() {
        let file =
            |name: &str| format!("diff --git a/{name} b/{name}\n+{}\n", "x".repeat(70 * 1024));
        let patch = format!("{}{}", file("a.rs"), file("b.rs"));
        let setting = settings::ReviewerSetting {
            prompt: "%{base} を含む指示".to_string(),
            ..settings::ReviewerSetting::default()
        };
        let prompt = review_prompt(
            &setting,
            "main",
            "task/x",
            "0123456789abcdef",
            " 2 files changed\n",
            &patch,
            &[],
            &[],
        );
        assert!(prompt.contains("main"));
        assert!(prompt.contains("task/x"));
        assert!(prompt.contains("0123456789"));
        assert!(
            !prompt.contains("0123456789a"),
            "merge-base は短くして見せる"
        );
        assert!(prompt.contains("VERDICT: LGTM"));
        assert!(
            prompt.contains("%{base} を含む指示"),
            "追加の指示は差し込みに通さない"
        );
        assert!(prompt.contains("diff --git a/a.rs"));
        assert!(
            !prompt.contains("diff --git a/b.rs"),
            "上限を超えた 2 つ目のファイルは切る"
        );
        assert!(prompt.contains(" 2 files changed"));
    }

    /// レビュー担当の名前でエージェント（とモデル）が分かり、元の担当の名前とは取り違えない。
    #[test]
    fn the_reviewer_thread_is_named_after_its_agent_and_model() {
        let plain = reviewer_thread_name("Codex", "");
        let with_model = reviewer_thread_name("Codex", "GPT-5.5");
        assert!(
            plain.starts_with("AI Review") && plain.contains("Codex"),
            "{plain}"
        );
        assert!(with_model.contains("Codex · GPT-5.5"), "{with_model}");
        assert!(is_reviewer_thread_name(&plain));
        assert!(is_reviewer_thread_name(&with_model));
        assert!(
            is_reviewer_thread_name("AI Review (Claude Code)"),
            "英語の名前でも同じスレッド"
        );
        assert!(is_reviewer_thread_name("AI Review（Claude Code）"));
        assert!(!is_reviewer_thread_name("Task"));
        assert!(!is_reviewer_thread_name("AI Reviewer の調査"));
    }

    #[test]
    fn findings_are_counted_from_the_bullets() {
        assert_eq!(count_findings("- a\n- b\n  * c\nVERDICT: CHANGES"), 3);
        assert_eq!(count_findings("1. a\n2) b\nVERDICT: CHANGES"), 2);
        assert_eq!(
            count_findings("箇条書きなし\nVERDICT: CHANGES"),
            1,
            "数えられなくても 1"
        );
    }

    /// 担当へ送る文面: 指摘があれば「判定して人間に説明し、指示を待つ・自分からは直さない」と頼み、返事の全文を
    /// 後ろに付ける（差し込みに通さない）。指摘が無ければ「一言報告」を頼む。どちらも「直して」とは頼まない。
    #[test]
    fn the_handoff_prompt_asks_the_owner_to_judge_and_explain_without_fixing() {
        let reply = "- a.rs:3 境界 %{count}\nVERDICT: CHANGES\n";
        let changes =
            review_handoff_prompt(ReviewVerdict::Changes, 1, "AI Review（Codex）", reply);
        assert!(
            matches_template(&changes, "fleet.ai_review_handoff_changes"),
            "{changes}"
        );
        assert!(changes.contains("AI Review（Codex）"), "{changes}");
        // 文面そのもの（ロケールに依らず ja で確かめる）: 判定・説明・指示待ち・直さない。「直して」とは頼まない。
        let ja = i18n::translate_in("ja", "fleet.ai_review_handoff_changes").expect("ja");
        for phrase in [
            "判定",
            "人間に説明",
            "指示を待って",
            "まだ直さないでください",
            "直すべき（この Task の範囲内）",
            "妥当だがこの Task の範囲外",
            "不要（誤り・好みの問題）",
            "1 件 1 行",
        ] {
            assert!(ja.contains(phrase), "{phrase}: {ja}");
        }
        assert!(!ja.contains("直してコミット"), "{ja}");
        // 範囲外の行の見出しは、拾う側（`review_backlog::parse_backlog_lines`）と同じ物を全ロケールで渡す。
        for locale in i18n::available_locales() {
            let heading = i18n::translate_in(locale, "fleet.ai_review_backlog_heading").expect("見出し");
            let template = i18n::translate_in(locale, "fleet.ai_review_handoff_changes").expect("文");
            assert!(template.contains("%{heading}"), "{locale}: {template}");
            let line = format!("{heading} 要点 — 理由");
            assert_eq!(
                super::super::review_backlog::parse_backlog_lines(&line),
                [("要点".to_string(), "理由".to_string())],
                "{locale}"
            );
        }
        assert!(
            changes.ends_with("- a.rs:3 境界 %{count}\nVERDICT: CHANGES"),
            "返事の全文を差し込みに通さず後ろへ: {changes}"
        );
        let lgtm = review_handoff_prompt(
            ReviewVerdict::Lgtm,
            0,
            "AI Review（Codex）",
            "問題なし\nVERDICT: LGTM",
        );
        assert!(
            matches_template(&lgtm, "fleet.ai_review_handoff_lgtm"),
            "{lgtm}"
        );
        assert!(lgtm.ends_with("VERDICT: LGTM"), "{lgtm}");
        let ja = i18n::translate_in("ja", "fleet.ai_review_handoff_lgtm").expect("ja");
        assert!(ja.contains("指摘はありませんでした") && ja.contains("一言"), "{ja}");
    }

    /// 台帳の `ai_review` は Captain へ渡す出来事で、LGTM / CHANGES と件数が 1 行で読める。
    #[test]
    fn the_ai_review_ledger_line_reaches_the_captain() {
        let event = |payload: &str| storage::RepositoryEvent {
            event: storage::TaskEventRecord {
                id: 7,
                task_id: "space-x".to_string(),
                kind: AI_REVIEW_EVENT.to_string(),
                payload: payload.to_string(),
                created_at: 1,
            },
            title: Some("境界の修正".to_string()),
        };
        let lines = super::super::captain::captain_wake_lines(&[
            event(r#"{"verdict":"changes","findings":3,"reviewer":"AI Review（Codex）"}"#),
            event(r#"{"verdict":"lgtm","findings":0,"reviewer":"AI Review（Codex）"}"#),
        ]);
        assert_eq!(lines.len(), 2, "{lines:?}");
        assert!(
            lines[0].contains("space-x")
                && lines[0].contains("AI Review（Codex）")
                && lines[0].contains('3')
                && matches_template(&lines[0], "fleet.ai_review_line_changes"),
            "{lines:?}"
        );
        assert!(
            matches_template(&lines[1], "fleet.ai_review_line_lgtm"),
            "{lines:?}"
        );
    }

    /// `text` がどれかのロケールの `key` の文面でできているか（差し込み `%{…}` の間の文字が順に全部ある）。
    /// 共有のロケールはほかの試験が並列で替えるので、今のロケールの `t!` と突き合わせない。
    fn matches_template(text: &str, key: &str) -> bool {
        i18n::available_locales().into_iter().any(|locale| {
            let Some(template) = i18n::translate_in(locale, key) else {
                return false;
            };
            let mut rest = text;
            template
                .split("%{")
                .map(|piece| piece.split_once('}').map_or(piece, |(_, literal)| literal))
                .all(|literal| match rest.find(literal) {
                    Some(position) => {
                        rest = &rest[position + literal.len()..];
                        true
                    }
                    None => false,
                })
        })
    }

    const CHANGES_REPLY: &str =
        "- task_change.rs:1 名前が曖昧\n- a.txt:2 末尾の改行\nVERDICT: CHANGES";

    /// レビュー担当の返事が来たことにする（エージェントを起こさずに `finish_ai_review` の後半を通す）。
    /// `follow_up` でなければ、necoder が頼んだレビューが走っている状態から。
    fn conclude(
        workspace: &Entity<Workspace>,
        space: &SpaceId,
        follow_up: bool,
        reply: &str,
        cx: &mut gpui::VisualTestContext,
    ) {
        workspace.update_in(cx, |workspace, _window, cx| {
            if !follow_up {
                workspace
                    .chrome
                    .ai_reviews
                    .insert(space.clone(), AiReviewState::Running);
            }
            let index = workspace.session_index_for_space(space).expect("Task");
            workspace.conclude_ai_review(
                index,
                space.clone(),
                follow_up,
                "AI Review（Codex）",
                reply.to_string(),
                cx,
            );
        });
        cx.run_until_parked();
    }

    /// Task の担当（席の無いスレッド）へ届いた AI Review の結果（人の発話の行・送信待ちを含む）。
    fn owner_prompts(workspace: &Workspace, space: &SpaceId, cx: &App) -> Vec<String> {
        let index = workspace.session_index_for_space(space).expect("Task");
        workspace.project_sessions.sessions[index]
            .fleet_agents
            .iter()
            .flat_map(|panel| {
                let read = panel.read(cx);
                (0..read.thread_count())
                    .filter(|thread| read.thread_seat(*thread).is_none())
                    .flat_map(|thread| {
                        read.transcript_lines(thread, 200)
                            .into_iter()
                            .filter(|(bullet, _)| bullet.as_ref() == "▸")
                            .map(|(_, text)| text.to_string())
                            .collect::<Vec<_>>()
                    })
                    .collect::<Vec<_>>()
            })
            .filter(|text| text.contains("VERDICT:"))
            .collect()
    }

    /// 台帳の `ai_review` の payload（古い順）。
    fn ai_review_events(storage: &storage::Storage, space: &SpaceId) -> Vec<String> {
        storage
            .load_task_events(&space.0)
            .expect("台帳を読める")
            .into_iter()
            .filter(|event| event.kind == AI_REVIEW_EVENT)
            .map(|event| event.payload)
            .collect()
    }

    #[test]
    fn the_reviewer_seat_is_read_only_without_mcp() {
        let seat = reviewer_seat();
        assert!(seat.read_only);
        assert!(seat.mcp_servers.is_empty());
        assert!(seat.allowed_tools.is_empty());
    }

    /// 2 回目からの依頼に、前回までの経緯（指摘・判定と理由・人間の指示と報告）が古い順に入る。1 回目には入らない。
    /// 人間が答える前は未決。窓を作り直しても残り、続きも書き足せる。別の Task や、同じフォルダに作り直した Task
    /// には混ざらない。競合を直させるボタンの文は、人間の返事に数えない。
    #[gpui::test]
    fn later_reviews_receive_the_history_of_the_same_task(cx: &mut gpui::TestAppContext) {
        let base = std::env::temp_dir().join(format!("necoder_ai_history_{}", std::process::id()));
        std::fs::remove_dir_all(&base).ok();
        std::fs::create_dir_all(base.join("repo")).expect("作業フォルダを作れる");
        let base = paths::canonicalize(&base).expect("正規化できる");
        let repo = base.join("repo");
        let git = |args: &[&str]| {
            child_process::command("git")
                .current_dir(&repo)
                .args(["-c", "user.email=t@t", "-c", "user.name=t"])
                .args(args)
                .output()
                .expect("git を起動できる")
        };
        if !git(&["init", "-q", "-b", "main"]).status.success() {
            return;
        }
        git(&["commit", "-q", "--allow-empty", "-m", "base"]);
        let roots = ["one", "two"].map(|name| base.join("repo-worktrees").join(name));
        for (name, root) in ["task/one", "task/two"].iter().zip(&roots) {
            let added = git(&["worktree", "add", "-q", "-b", name, root.to_str().expect("パス")]);
            assert!(added.status.success(), "{added:?}");
        }
        let settings_path = base.join("settings.json");
        std::fs::write(&settings_path, r#"{"onboarded":true,"agent_prewarm":false}"#)
            .expect("設定を書ける");
        cx.update(|cx| settings::init(Some(settings_path), None, cx));
        let storage = storage::Storage::open(&base.join("necoder.db")).expect("台帳を開ける");
        let open_window = |cx: &mut gpui::VisualTestContext| {
            let sources = vec![repo.clone(), roots[0].clone(), roots[1].clone()];
            let persistence = crate::persistence::WindowPersistence {
                storage: Some(storage.clone()),
                window_id: Some("ai-history".to_string()),
            };
            let workspace = cx.update(|_, cx| {
                cx.new(|cx| Workspace::new(sources, Theme::dark(), Some(persistence), cx))
            });
            cx.run_until_parked();
            workspace.update(cx, |workspace, _| {
                for session in &mut workspace.project_sessions.sessions {
                    session._watch = None;
                    session._watch_pump = None;
                }
            });
            workspace
        };
        let cx = cx.add_empty_window();
        let space_of = |workspace: &Entity<Workspace>, root: &Path, cx: &gpui::VisualTestContext| {
            workspace.read_with(cx, |workspace, _| {
                let slot = workspace
                    .project_sessions
                    .projects
                    .iter()
                    .find(|slot| slot.worktree.root() == root);
                slot.expect("Task がレールにある").task_space.id.clone()
            })
        };
        // レビューを頼み、レビュー担当に届いた依頼の全文を返す。
        let request = |workspace: &Entity<Workspace>, space: &SpaceId, cx: &mut gpui::VisualTestContext| {
            let prompt = workspace.update_in(cx, |workspace, _window, cx| {
                let diff = Ok((
                    "0123456789abc".to_string(),
                    " cache.rs | 1 +".to_string(),
                    "diff --git a/cache.rs b/cache.rs\n+fn cache() {}\n".to_string(),
                ));
                let reviewer = settings::ReviewerSetting::default();
                workspace.chrome.ai_reviews.remove(space);
                workspace.send_ai_review(space.clone(), 0, &reviewer, "main", "task/one", diff, cx);
                let index = workspace.session_index_for_space(space).expect("Task");
                let panel = workspace.project_sessions.sessions[index].fleet_agents[0].read(cx);
                let thread = panel.seat_thread(AI_REVIEW_SEAT).expect("レビュー担当");
                let sent = panel
                    .transcript_lines(thread, 200)
                    .into_iter()
                    .rfind(|(bullet, _)| bullet.as_ref() == "▸");
                sent.expect("依頼").1.to_string()
            });
            cx.run_until_parked();
            prompt
        };
        // 担当のスレッドの出来事を流す（`reply` が `None` なら人間の送信、あれば走り切ったターン）。
        let owner_event = |workspace: &Entity<Workspace>,
                           space: &SpaceId,
                           prompt: &str,
                           reply: Option<&str>,
                           cx: &mut gpui::VisualTestContext| {
            workspace.update(cx, |workspace, cx| {
                let thread_id = workspace.ai_review_rounds(space).last().expect("回").owner_thread();
                let thread_id = SharedString::from(thread_id.expect("担当"));
                let index = workspace.session_index_for_space(space).expect("Task");
                let panel = workspace.project_sessions.sessions[index].fleet_agents[0].clone();
                panel.update(cx, |_, cx| {
                    cx.emit(match reply {
                        None => agent_panel::PanelEvent::HumanSend {
                            thread: "担当".into(),
                            thread_id,
                            text: prompt.to_string(),
                        },
                        Some(reply) => agent_panel::PanelEvent::TurnExchanges {
                            thread_id,
                            exchanges: vec![agent_panel::TurnExchange {
                                prompt: prompt.to_string().into(),
                                automatic: false,
                                reply: reply.to_string(),
                            }],
                            completed: true,
                        },
                    });
                });
            });
            cx.run_until_parked();
        };
        let in_order = |text: &str, pieces: &[&str]| {
            let mut rest = text;
            for piece in pieces {
                let position = rest.find(piece).unwrap_or_else(|| panic!("{piece} が無い: {text}"));
                rest = &rest[position + piece.len()..];
            }
        };

        let workspace = open_window(cx);
        let (one, two) = (
            space_of(&workspace, &roots[0], cx),
            space_of(&workspace, &roots[1], cx),
        );
        // 1 回目: 経緯の節が無い、今までどおりの文。
        let first = request(&workspace, &one, cx);
        assert!(!matches_template(&first, "fleet.ai_review_history_heading"), "{first}");

        conclude(&workspace, &one, false, "1. 境界の誤り\n2. 名前が曖昧\nVERDICT: CHANGES", cx);
        let handoff = workspace.update(cx, |workspace, cx| {
            owner_prompts(workspace, &one, cx).pop().expect("担当へ渡した文")
        });
        // 判定を渡す前から走っていた作業の報告は、判定ではない。
        owner_event(&workspace, &one, "先に頼んだこと", Some("関係のない報告"), cx);
        owner_event(&workspace, &one, &handoff, Some("1 は直すべき。2 は不要: 既存の流儀どおり"), cx);
        let conflict = "統合先を取り込んで競合を直して";
        workspace.update(cx, |workspace, _| {
            workspace.chrome.ai_review_unrelated_prompts.insert(conflict.to_string());
        });
        owner_event(&workspace, &one, conflict, None, cx);

        // 人間がまだ答えていない: 判定は入るが未決。中断したレビューは経緯に入らない。
        let second = request(&workspace, &one, cx);
        in_order(
            &second,
            &["1. 境界の誤り", "2 は不要: 既存の流儀どおり", "diff --git a/cache.rs"],
        );
        assert!(matches_template(&second, "fleet.ai_review_history_undecided"), "{second}");
        assert!(!second.contains("関係のない報告") && !second.contains(conflict), "{second}");
        workspace.update_in(cx, |workspace, _window, cx| {
            workspace.chrome.ai_reviews.insert(one.clone(), AiReviewState::Running);
            let index = workspace.session_index_for_space(&one).expect("Task");
            let panel = workspace.project_sessions.sessions[index].fleet_agents[0].clone();
            workspace.finish_ai_review(index, &panel, false, None, cx);
            assert_eq!(workspace.ai_review_rounds(&one).len(), 1, "中断は数えない");
        });

        // 窓を作り直した後に人間が答えても、続きとして書き足される。
        let workspace = open_window(cx);
        owner_event(&workspace, &one, "1 だけ直して", None, cx);
        owner_event(&workspace, &one, "1 だけ直して", Some("1 を直した"), cx);
        let second = request(&workspace, &one, cx);
        in_order(
            &second,
            &["1. 境界の誤り", "2 は不要: 既存の流儀どおり", "1 だけ直して", "1 を直した"],
        );
        assert!(!matches_template(&second, "fleet.ai_review_history_undecided"), "{second}");

        // 3 回目: 指摘なしの回はその旨だけ・4 回目まで順に並ぶ。
        conclude(&workspace, &one, false, "問題なし、と本文\nVERDICT: LGTM", cx);
        let third = request(&workspace, &one, cx);
        in_order(&third, &["1 を直した", "VERDICT: LGTM", "diff --git a/cache.rs"]);
        assert!(!third.contains("問題なし、と本文"), "{third}");
        conclude(&workspace, &one, false, "- 新しい指摘\nVERDICT: CHANGES", cx);
        // 判定の行の無い返事（モデルが使えない警告だけ等）は経緯に入らない。
        conclude(&workspace, &one, false, "Warning: model is not supported", cx);

        // 保存した物だけから作り直しても同じ。別の Task には混ざらない。
        let workspace = open_window(cx);
        let fourth = request(&workspace, &one, cx);
        in_order(&fourth, &["1. 境界の誤り", "VERDICT: LGTM", "- 新しい指摘"]);
        assert!(!fourth.contains("model is not supported"), "{fourth}");
        let other = request(&workspace, &two, cx);
        assert!(!matches_template(&other, "fleet.ai_review_history_heading"), "{other}");

        // レビュー担当への聞き返しが送信待ちにあると、ターンの終わりが届く時には次の文が transcript に
        // 積まれている。それでもレビューの返事を取り損ねない。
        workspace.update(cx, |workspace, cx| {
            workspace.chrome.ai_reviews.insert(one.clone(), AiReviewState::Running);
            let index = workspace.session_index_for_space(&one).expect("Task");
            let panel = workspace.project_sessions.sessions[index].fleet_agents[0].clone();
            panel.update(cx, |panel, cx| {
                let thread = panel.seat_thread(AI_REVIEW_SEAT).expect("レビュー担当");
                let name = panel.thread_name(thread).expect("名前");
                let thread_id = panel.thread_id(thread).expect("id");
                panel.debug_push_agent_reply(thread, "- 取り損ねない指摘\nVERDICT: CHANGES", cx);
                cx.emit(agent_panel::PanelEvent::TurnExchanges {
                    thread_id: thread_id.clone(),
                    exchanges: vec![agent_panel::TurnExchange {
                        prompt: "レビューの依頼".into(),
                        automatic: false,
                        reply: "- 取り損ねない指摘\nVERDICT: CHANGES".to_string(),
                    }],
                    completed: true,
                });
                cx.emit(agent_panel::PanelEvent::TurnEnded {
                    thread: name,
                    thread_id,
                    color: gpui::black(),
                    summary: "完了".into(),
                    digest: None,
                    outcome: agent_panel::TurnOutcome::Completed,
                    muted: true,
                });
                panel.send_user_prompt_to(thread, "1 はなぜ?".to_string(), cx);
            });
        });
        cx.run_until_parked();
        let after = request(&workspace, &one, cx);
        assert!(after.contains("- 取り損ねない指摘"), "{after}");

        // 同じフォルダに新しい Task を作ったら、前の Task の経緯は引き継がない。
        workspace.update(cx, |workspace, _| workspace.forget_ai_review_history(&one));
        let workspace = open_window(cx);
        let fresh = request(&workspace, &one, cx);
        assert!(!matches_template(&fresh, "fleet.ai_review_history_heading"), "{fresh}");
        std::fs::remove_dir_all(&base).ok();
    }

    /// 範囲外の指摘の置き場（FLEET-V2 §4.6）: 担当の判定（渡した文への走り切った返事）の見出しの行だけが入り、同じ要点は
    /// 1 件。見出しの無い判定・人間の問いへの返事・レビュー担当への聞き返し・中断した判定や中断したレビューからは入らない。
    /// 2 回目からの依頼には「範囲外として見送り済み」が載り、別の Task や作り直した Task には載らない（置き場には残る）。
    #[gpui::test]
    fn out_of_scope_findings_are_kept_and_the_next_review_skips_them(cx: &mut gpui::TestAppContext) {
        let base = std::env::temp_dir().join(format!("necoder_ai_backlog_{}", std::process::id()));
        std::fs::remove_dir_all(&base).ok();
        std::fs::create_dir_all(base.join("repo")).expect("作業フォルダを作れる");
        let base = paths::canonicalize(&base).expect("正規化できる");
        let repo = base.join("repo");
        let git = |args: &[&str]| {
            child_process::command("git")
                .current_dir(&repo)
                .args(["-c", "user.email=t@t", "-c", "user.name=t"])
                .args(args)
                .output()
                .expect("git を起動できる")
        };
        if !git(&["init", "-q", "-b", "main"]).status.success() {
            return;
        }
        git(&["commit", "-q", "--allow-empty", "-m", "base"]);
        let roots = ["one", "two"].map(|name| base.join("repo-worktrees").join(name));
        for (name, root) in ["task/one", "task/two"].iter().zip(&roots) {
            let added = git(&["worktree", "add", "-q", "-b", name, root.to_str().expect("パス")]);
            assert!(added.status.success(), "{added:?}");
        }
        let settings_path = base.join("settings.json");
        std::fs::write(&settings_path, r#"{"onboarded":true,"agent_prewarm":false}"#)
            .expect("設定を書ける");
        cx.update(|cx| settings::init(Some(settings_path), None, cx));
        let storage = storage::Storage::open(&base.join("necoder.db")).expect("台帳を開ける");
        let cx = cx.add_empty_window();
        let persistence = crate::persistence::WindowPersistence {
            storage: Some(storage.clone()),
            window_id: Some("ai-backlog".to_string()),
        };
        let sources = vec![repo.clone(), roots[0].clone(), roots[1].clone()];
        let workspace = cx.update(|_, cx| {
            cx.new(|cx| Workspace::new(sources, Theme::dark(), Some(persistence), cx))
        });
        cx.run_until_parked();
        let (one, two, repository) = workspace.update(cx, |workspace, _| {
            for session in &mut workspace.project_sessions.sessions {
                session._watch = None;
                session._watch_pump = None;
            }
            let space = |root: &Path| {
                let slot = workspace
                    .project_sessions
                    .projects
                    .iter()
                    .find(|slot| slot.worktree.root() == root);
                slot.expect("Task がレールにある").task_space.id.clone()
            };
            (
                space(&roots[0]),
                space(&roots[1]),
                workspace.project_sessions.projects[0].repository_key().to_string(),
            )
        });
        let heading = i18n::t!("fleet.ai_review_backlog_heading");
        let points = || -> Vec<String> {
            storage
                .load_review_backlog(&repository, None)
                .expect("置き場を読める")
                .into_iter()
                .map(|record| format!("{} — {}", record.point, record.reason))
                .collect()
        };
        let request = |space: &SpaceId, cx: &mut gpui::VisualTestContext| {
            let prompt = workspace.update_in(cx, |workspace, _window, cx| {
                let diff = Ok((
                    "0123456789abc".to_string(),
                    " cache.rs | 1 +".to_string(),
                    "diff --git a/cache.rs b/cache.rs\n+fn cache() {}\n".to_string(),
                ));
                let reviewer = settings::ReviewerSetting::default();
                workspace.chrome.ai_reviews.remove(space);
                workspace.send_ai_review(space.clone(), 0, &reviewer, "main", "task/one", diff, cx);
                let index = workspace.session_index_for_space(space).expect("Task");
                let panel = workspace.project_sessions.sessions[index].fleet_agents[0].read(cx);
                let thread = panel.seat_thread(AI_REVIEW_SEAT).expect("レビュー担当");
                let sent = panel
                    .transcript_lines(thread, 200)
                    .into_iter()
                    .rfind(|(bullet, _)| bullet.as_ref() == "▸");
                sent.expect("依頼").1.to_string()
            });
            cx.run_until_parked();
            prompt
        };
        // 担当のスレッドの出来事（`reply` が `None` なら人間の送信・あれば終わったターン）。
        let owner_event = |space: &SpaceId,
                           prompt: &str,
                           reply: Option<&str>,
                           completed: bool,
                           cx: &mut gpui::VisualTestContext| {
            workspace.update(cx, |workspace, cx| {
                let thread_id = workspace.ai_review_rounds(space).last().expect("回").owner_thread();
                let thread_id = SharedString::from(thread_id.expect("担当"));
                let index = workspace.session_index_for_space(space).expect("Task");
                let panel = workspace.project_sessions.sessions[index].fleet_agents[0].clone();
                panel.update(cx, |_, cx| {
                    cx.emit(match reply {
                        None => agent_panel::PanelEvent::HumanSend {
                            thread: "担当".into(),
                            thread_id,
                            text: prompt.to_string(),
                        },
                        Some(reply) => agent_panel::PanelEvent::TurnExchanges {
                            thread_id,
                            exchanges: vec![agent_panel::TurnExchange {
                                prompt: prompt.to_string().into(),
                                automatic: false,
                                reply: reply.to_string(),
                            }],
                            completed,
                        },
                    });
                });
            });
            cx.run_until_parked();
        };
        let handoff = |space: &SpaceId, cx: &mut gpui::VisualTestContext| {
            workspace.update(cx, |workspace, cx| {
                owner_prompts(workspace, space, cx).pop().expect("担当へ渡した文")
            })
        };

        let first = request(&one, cx);
        assert!(!matches_template(&first, "fleet.ai_review_deferred_heading"), "{first}");
        conclude(&workspace, &one, false, "1. 境界の誤り\n2. ログの書式\nVERDICT: CHANGES", cx);
        let sent = handoff(&one, cx);
        let judgement = format!(
            "1 は直すべき。2 は範囲外。\n{heading} ログの書式を揃える — この Task は速度の話\n- {heading} ログの書式を 揃える — 同じ要点"
        );
        // 中断した判定からは入らない。
        owner_event(&one, &sent, Some(&judgement), false, cx);
        assert!(points().is_empty(), "{:?}", points());
        // 走り切った判定から入る。同じ要点を 2 回書いても 1 件。
        owner_event(&one, &sent, Some(&judgement), true, cx);
        assert_eq!(points(), ["ログの書式を揃える — この Task は速度の話"]);

        // 2 回目の依頼: 経緯の後・差分の前に「見送り済み」が載る。
        let second = request(&one, cx);
        let deferred = second
            .find(&i18n::t!("fleet.ai_review_deferred_heading"))
            .unwrap_or_else(|| panic!("見送り済みが無い: {second}"));
        let history = second.find(&i18n::t!("fleet.ai_review_history_heading")).expect("経緯");
        let diff = second.find("diff --git a/cache.rs").expect("差分");
        assert!(history < deferred && deferred < diff, "{second}");
        assert!(second[deferred..diff].contains("ログの書式を揃える — この Task は速度の話"), "{second}");

        // 見出しの無い判定・人間の問いへの返事・レビュー担当への聞き返し・中断したレビューからは入らない。
        conclude(&workspace, &one, false, "- 名前が曖昧\nVERDICT: CHANGES", cx);
        let sent = handoff(&one, cx);
        owner_event(&one, &sent, Some("名前は不要（既存の流儀どおり）。設定は範囲外だと思う"), true, cx);
        owner_event(&one, "設定は何が問題?", None, true, cx);
        owner_event(&one, "設定は何が問題?", Some(&format!("{heading} 設定の既定値 — 別の機能")), true, cx);
        conclude(&workspace, &one, true, &format!("{heading} 再試行 — 聞き返し\nVERDICT: CHANGES"), cx);
        workspace.update_in(cx, |workspace, _window, cx| {
            workspace.chrome.ai_reviews.insert(one.clone(), AiReviewState::Running);
            let index = workspace.session_index_for_space(&one).expect("Task");
            let panel = workspace.project_sessions.sessions[index].fleet_agents[0].clone();
            workspace.finish_ai_review(index, &panel, false, None, cx);
        });
        assert_eq!(points(), ["ログの書式を揃える — この Task は速度の話"]);

        // 後の回で同じ要点をまた書いても 1 件のまま。
        conclude(&workspace, &one, false, "- ログの書式\nVERDICT: CHANGES", cx);
        let sent = handoff(&one, cx);
        owner_event(&one, &sent, Some(&format!("{heading} ログの書式を揃える — まだ範囲外")), true, cx);
        assert_eq!(points().len(), 1, "{:?}", points());

        // 置き場へ書けなかった（ここでは DB を外して取り込みを空振りさせる）判定も、次の依頼の前に保存済みの判定から
        // 取り込み直して回復する。
        conclude(&workspace, &one, false, "- 上限\nVERDICT: CHANGES", cx);
        let sent = handoff(&one, cx);
        let storage_of_window = workspace.update(cx, |workspace, _| workspace.persistence.storage.take());
        owner_event(&one, &sent, Some(&format!("{heading} 再試行の上限 — 別の話")), true, cx);
        workspace.update(cx, |workspace, _| workspace.persistence.storage = storage_of_window);
        assert_eq!(points().len(), 1, "書けなかった: {:?}", points());
        let recovered = request(&one, cx);
        assert!(points().contains(&"再試行の上限 — 別の話".to_string()), "{:?}", points());
        assert!(recovered.contains("再試行の上限 — 別の話"), "{recovered}");

        // 別の Task の依頼には載らない。同じフォルダに作り直した Task にも載らない（置き場には残る）。
        let other = request(&two, cx);
        assert!(!matches_template(&other, "fleet.ai_review_deferred_heading"), "{other}");
        workspace.update(cx, |workspace, _| workspace.forget_ai_review_history(&one));
        let fresh = request(&one, cx);
        assert!(!matches_template(&fresh, "fleet.ai_review_deferred_heading"), "{fresh}");
        assert_eq!(points().len(), 2, "置き場には残る");
        std::fs::remove_dir_all(&base).ok();
    }

    /// 実 git: 左ボタンでレビュー担当が同じ Task の worktree に 1 本増え、読み取り専用の席に座り、
    /// 統合先との merge-base から Task ブランチまでの差分（統合先の後のコミットは含まない）を受け取る。
    /// ▾ で保存した設定（エージェント・モデル・追加の指示）は repo ごとに残り、左ボタンにそのまま効く。
    /// レビュー担当のターン（ここではエージェントが無いので失敗）は Task の phase を動かさない。
    /// 終わったら結果（CHANGES / LGTM）が判定を頼む文面つきで元の担当へ自動で届き、台帳に 1 行残る。
    /// 聞き返しのターンでは送らない。
    #[gpui::test]
    fn an_ai_review_reads_changes_read_only_and_hands_the_result_to_the_task_owner(
        cx: &mut gpui::TestAppContext,
    ) {
        let base = std::env::temp_dir().join(format!("necoder_ai_review_{}", std::process::id()));
        std::fs::remove_dir_all(&base).ok();
        std::fs::create_dir_all(base.join("repo")).expect("作業フォルダを作れる");
        let base = paths::canonicalize(&base).expect("正規化できる");
        let repo = base.join("repo");
        let task = base.join("repo-worktrees").join("review");
        let git = |dir: &Path, args: &[&str]| {
            child_process::command("git")
                .current_dir(dir)
                .args([
                    "-c",
                    "user.email=t@t",
                    "-c",
                    "user.name=t",
                    "-c",
                    "core.autocrlf=false",
                ])
                .args(args)
                .output()
                .expect("git を起動できる")
        };
        if !git(&repo, &["init", "-q", "-b", "main"]).status.success() {
            return;
        }
        std::fs::write(repo.join("a.txt"), "base\n").expect("書ける");
        git(&repo, &["add", "-A"]);
        git(&repo, &["commit", "-qm", "base"]);
        let added = git(
            &repo,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "task/review",
                task.to_str().expect("パス"),
            ],
        );
        assert!(added.status.success(), "{added:?}");
        std::fs::write(task.join("task_change.rs"), "fn task_only() {}\n").expect("書ける");
        git(&task, &["add", "-A"]);
        git(&task, &["commit", "-qm", "task"]);
        // コミットしていない変更（未ステージの編集・新規ファイル）もレビューの範囲に入る。
        std::fs::write(task.join("a.txt"), "base\nunstaged_edit\n").expect("書ける");
        std::fs::write(task.join("untracked_new.rs"), "fn fresh() {}\n").expect("書ける");
        // 分岐の後に統合先だけが進んだ分は、レビューの範囲に入らない。
        std::fs::write(repo.join("main_only.txt"), "main later\n").expect("書ける");
        git(&repo, &["add", "-A"]);
        git(&repo, &["commit", "-qm", "main later"]);
        let settings_path = base.join("settings.json");
        std::fs::write(
            &settings_path,
            r#"{"onboarded":true,"agent_prewarm":false}"#,
        )
        .expect("設定を書ける");
        cx.update(|cx| settings::init(Some(settings_path), None, cx));
        let storage = storage::Storage::open(&base.join("necoder.db")).expect("台帳を開ける");
        let persistence = crate::persistence::WindowPersistence {
            storage: Some(storage.clone()),
            window_id: Some("ai-review".to_string()),
        };
        let (workspace, cx) = cx.add_window_view(|_, cx| {
            Workspace::new(
                vec![repo.clone(), task.clone()],
                Theme::dark(),
                Some(persistence),
                cx,
            )
        });
        // ▾ で設定を選んで保存する（repo ごと）。
        let (space, repository_id) = workspace.update_in(cx, |workspace, _window, cx| {
            for session in &mut workspace.project_sessions.sessions {
                session._watch = None;
                session._watch_pump = None;
            }
            let index = workspace
                .project_sessions
                .projects
                .iter()
                .position(|slot| slot.worktree.root() == task.as_path())
                .expect("Task がレールにある");
            let slot = &mut workspace.project_sessions.projects[index];
            slot.task_space.phase = TaskPhase::ReviewReady;
            let space = slot.task_space.id.clone();
            let repository_id = slot.repository_key().to_string();
            workspace.open_ai_review_popover(space.clone(), point(px(400.), px(40.)), cx);
            workspace.set_ai_review_draft(Some("Codex".to_string()), "gpt-review".to_string(), cx);
            if let Some(popover) = workspace.chrome.ai_review_popover.as_ref() {
                popover
                    .prompt
                    .update(cx, |editor, cx| editor.set_plain_text("性能も見て", cx));
            }
            workspace.save_ai_review_popover(false, cx);
            (space, repository_id)
        });
        let saved = cx.update(|_, cx| settings::get(cx).ai_review.get(&repository_id).cloned());
        let saved = saved.expect("repo ごとに保存される");
        assert_eq!(saved.reviewers.len(), 1, "レビュアーの一覧で持つ");
        assert_eq!(saved.reviewers[0].role, settings::AI_REVIEW_ROLE_CODE);
        assert_eq!(saved.reviewers[0].agent, "Codex");
        assert_eq!(saved.reviewers[0].model, "gpt-review");
        assert_eq!(saved.reviewers[0].prompt, "性能も見て");

        // 左ボタン = 保存した設定のまま始める。
        workspace.update_in(cx, |workspace, _window, cx| {
            workspace.start_ai_review(space.clone(), cx);
        });
        cx.run_until_parked();
        workspace.update_in(cx, |workspace, _window, cx| {
            let index = workspace.session_index_for_space(&space).expect("Task");
            let panel = workspace.project_sessions.sessions[index].fleet_agents[0].clone();
            let read = panel.read(cx);
            let thread = read
                .seat_thread(AI_REVIEW_SEAT)
                .expect("レビュー担当が 1 本増える");
            let name = read.thread_name(thread).expect("名前");
            assert!(is_reviewer_thread_name(&name));
            assert!(
                name.contains("Codex") && name.contains("gpt-review"),
                "名前でエージェントとモデルが分かる: {name}"
            );
            assert!(
                read.thread_seat(thread).expect("席").read_only,
                "読み取り専用の席"
            );
            assert_eq!(read.thread_agent(thread).as_deref(), Some("Codex"));
            assert_eq!(read.thread_model(thread).as_deref(), Some("gpt-review"));
            let sent: String = read
                .transcript_lines(thread, 50)
                .into_iter()
                .filter(|(bullet, _)| bullet.as_ref() == "▸")
                .map(|(_, text)| text.to_string())
                .collect();
            assert!(
                sent.contains("task_change.rs"),
                "Task のコミットを見る: {sent}"
            );
            assert!(
                sent.contains("unstaged_edit") && sent.contains("untracked_new.rs"),
                "コミットしていない変更と新規ファイルも見る: {sent}"
            );
            assert!(
                !sent.contains("main_only.txt"),
                "統合先の後のコミットは見ない"
            );
            assert!(sent.contains("性能も見て"), "追加の指示が入る");
            assert!(sent.contains("task/review"));
            assert_eq!(
                workspace.project_sessions.projects[index].task_space.phase,
                TaskPhase::ReviewReady,
                "レビュー担当のターンは phase を動かさない"
            );
        });

        // 「指摘 N 件 · 開く」でレビュー担当のスレッドが前面に来る（元の担当から切り替わる）。
        workspace.update_in(cx, |workspace, _window, cx| {
            let index = workspace.session_index_for_space(&space).expect("Task");
            let panel = workspace.project_sessions.sessions[index].fleet_agents[0].clone();
            let owner = (0..panel.read(cx).thread_count())
                .find(|thread| panel.read(cx).thread_seat(*thread).is_none())
                .expect("元の担当");
            panel.update(cx, |panel, cx| panel.focus_thread(owner, cx));
            workspace.open_ai_review_thread(space.clone(), cx);
            let read = panel.read(cx);
            assert_eq!(Some(read.active_thread()), read.seat_thread(AI_REVIEW_SEAT));
            assert_eq!(
                workspace.project_sessions.sessions[index].agent_panel, panel,
                "カードの会話はそのパネル"
            );
        });

        // 人が聞き返したターン（`VERDICT:` の行の無い返事・失敗）は指摘を消さない。
        workspace.update_in(cx, |workspace, _window, cx| {
            workspace.chrome.ai_reviews.insert(
                space.clone(),
                AiReviewState::Findings("- 前の指摘\nVERDICT: CHANGES".to_string()),
            );
            let index = workspace.session_index_for_space(&space).expect("Task");
            let panel = workspace.project_sessions.sessions[index].fleet_agents[0].clone();
            workspace.finish_ai_review(index, &panel, true, None, cx);
            workspace.finish_ai_review(index, &panel, false, Some("切れた"), cx);
            assert!(
                matches!(
                    workspace.chrome.ai_reviews.get(&space),
                    Some(AiReviewState::Findings(_))
                ),
                "聞き返しでは指摘が残る"
            );
        });

        // necoder が頼んだレビューが CHANGES で終わった: 判定を頼む文面つきで担当へ自動で届き、台帳に 1 行残る。
        conclude(&workspace, &space, false, CHANGES_REPLY, cx);
        workspace.update_in(cx, |workspace, _window, cx| {
            assert!(
                matches!(
                    workspace.chrome.ai_reviews.get(&space),
                    Some(AiReviewState::Findings(reply)) if reply.contains("名前が曖昧")
                ),
                "カードの「指摘 N 件 · 開く」は残す"
            );
            let sent = owner_prompts(workspace, &space, cx);
            assert_eq!(sent.len(), 1, "担当へ 1 通: {sent:?}");
            assert!(
                sent[0].contains("名前が曖昧") && sent[0].contains("VERDICT: CHANGES"),
                "指摘の本文と VERDICT が届く: {sent:?}"
            );
            assert!(
                matches_template(&sent[0], "fleet.ai_review_handoff_changes"),
                "判定して説明を頼み、直させない文面: {sent:?}"
            );
            assert!(
                workspace.chrome.ai_review_handoffs.is_empty(),
                "送った本文の覚えは HumanSend で外れる"
            );
        });
        let ledger = ai_review_events(&storage, &space);
        assert_eq!(ledger.len(), 1, "台帳に 1 行: {ledger:?}");
        // 「N 回目」は台帳から数える（1 回目も同じ書き方で、指摘の前に出る）。読むのは review_ready / merge_ready の
        // Task だけ（試験では担当を起こせず phase が動くので、ボタンの出る phase に戻してから読む）。
        let round_label = |workspace: &Entity<Workspace>, cx: &mut gpui::VisualTestContext| {
            workspace.update_in(cx, |workspace, _window, _cx| {
                let index = workspace.session_index_for_space(&space).expect("Task");
                workspace.project_sessions.projects[index].task_space.phase = TaskPhase::ReviewReady;
                workspace.load_ai_review_round_counts();
                workspace
                    .ai_review_button(&space, TaskPhase::ReviewReady)
                    .round
                    .map(|label| label.to_string())
            })
        };
        let first = round_label(&workspace, cx).expect("1 回目が出る");
        assert!(
            matches_template(&first, "fleet.ai_review_round") && first.contains('1'),
            "{first}"
        );
        assert!(
            ledger[0].contains("\"changes\"") && ledger[0].contains("\"findings\":2"),
            "{ledger:?}"
        );
        assert!(
            !storage
                .load_task_events(&space.0)
                .expect("台帳を読める")
                .iter()
                .any(|event| event.kind == "human_send"),
            "自動で送った物は人の発話として残さない"
        );

        // 聞き返しのターンは `VERDICT:` の行で答え直しても担当へ送らず、台帳にも残さない。
        conclude(&workspace, &space, true, "見直した\n- 1 つだけ\nVERDICT: CHANGES", cx);
        workspace.update_in(cx, |workspace, _window, cx| {
            assert_eq!(owner_prompts(workspace, &space, cx).len(), 1, "増えない");
            assert!(matches!(
                workspace.chrome.ai_reviews.get(&space),
                Some(AiReviewState::Findings(reply)) if reply.contains("1 つだけ")
            ));
        });
        assert_eq!(ai_review_events(&storage, &space).len(), 1);
        assert_eq!(round_label(&workspace, cx), Some(first.clone()), "聞き返しは数えない");

        // LGTM: 指摘なしを担当へ返し（一言報告を頼む）、台帳にもう 1 行。カードの指摘は消える。
        // 台帳に書き終える前（背景の書き込みがまだ）に描いても、前の回数（1 回目）は出さない。
        workspace.update_in(cx, |workspace, _window, cx| {
            workspace
                .chrome
                .ai_reviews
                .insert(space.clone(), AiReviewState::Running);
            let index = workspace.session_index_for_space(&space).expect("Task");
            workspace.conclude_ai_review(
                index,
                space.clone(),
                false,
                "AI Review（Codex）",
                "問題なし\nVERDICT: LGTM".to_string(),
                cx,
            );
            workspace.load_ai_review_round_counts();
            assert!(
                workspace
                    .ai_review_button(&space, TaskPhase::ReviewReady)
                    .round
                    .is_none(),
                "書き終えるまで回数を出さない"
            );
        });
        cx.run_until_parked();
        workspace.update_in(cx, |workspace, _window, cx| {
            assert!(workspace.chrome.ai_reviews.get(&space).is_none());
            let sent = owner_prompts(workspace, &space, cx);
            assert_eq!(sent.len(), 2, "{sent:?}");
            assert!(
                matches_template(&sent[1], "fleet.ai_review_handoff_lgtm"),
                "指摘なしを返して一言報告を頼む: {sent:?}"
            );
        });
        let ledger = ai_review_events(&storage, &space);
        assert_eq!(ledger.len(), 2, "{ledger:?}");
        assert!(ledger[1].contains("\"lgtm\""), "{ledger:?}");
        let second = round_label(&workspace, cx).expect("指摘が無くても回数は出る");
        assert!(
            matches_template(&second, "fleet.ai_review_round") && second.contains('2'),
            "再レビューも 1 回: {second}"
        );
        workspace.update_in(cx, |workspace, _window, _cx| {
            workspace
                .chrome
                .ai_reviews
                .insert(space.clone(), AiReviewState::Running);
            assert!(
                workspace
                    .ai_review_button(&space, TaskPhase::ReviewReady)
                    .round
                    .is_none(),
                "走っている間は出さない（終わった回数と食い違う）"
            );
            workspace.chrome.ai_reviews.remove(&space);
        });

        // オレンジの強調: 衝突を確かめて merge_ready に進んでも、AI Review がまだ見ていなければ目立ったまま。
        // レビュー担当の返事が届いた所は、席のスレッドに返事を足してからターンの終わりを流して作る。
        let review_and_reply = |workspace: &mut Workspace, reply: &str, cx: &mut Context<Workspace>| {
            let index = workspace.session_index_for_space(&space).expect("Task");
            let panel = workspace.project_sessions.sessions[index].fleet_agents[0].clone();
            panel.update(cx, |panel, cx| {
                let thread = panel.seat_thread(AI_REVIEW_SEAT).expect("レビュー担当");
                panel.debug_push_agent_reply(thread, reply, cx);
            });
            workspace.finish_ai_review(index, &panel, true, None, cx);
        };
        // レビューを依頼した所（差分を取り終えて送った所）。差分の取り方は上で確かめたので、ここは送る段から
        // 入る（試験ではエージェントが居ないので、待つと依頼がすぐ失敗に変わる＝待たずに同じ更新の中で続ける）。
        let send_review = |workspace: &mut Workspace, cx: &mut Context<Workspace>| {
            let epoch = workspace.task_work_epoch(&space);
            let reviewer = settings::ReviewerSetting::default();
            let diff = Ok((
                "base".to_string(),
                " task_change.rs | 1 +".to_string(),
                "diff --git a/task_change.rs b/task_change.rs\n+fn task_only() {}\n".to_string(),
            ));
            workspace.chrome.ai_reviews.remove(&space);
            workspace.send_ai_review(space.clone(), epoch, &reviewer, "main", "task/review", diff, cx);
            assert!(
                matches!(workspace.chrome.ai_reviews.get(&space), Some(AiReviewState::Running)),
                "レビューの依頼が送れている"
            );
        };
        workspace.update_in(cx, |workspace, _window, _cx| {
            // 上の LGTM で今の変更は見終えている。担当のターンが始まれば（新しい変更）また目立たせる。
            assert!(!workspace.ai_review_emphasized(&space, TaskPhase::MergeReady));
            let index = workspace.session_index_for_space(&space).expect("Task");
            workspace.note_task_turn_started(index);
            for phase in [
                TaskPhase::Working,
                TaskPhase::Blocked,
                TaskPhase::ChangesRequested,
                TaskPhase::Integrating,
                TaskPhase::Integrated,
            ] {
                assert!(!workspace.ai_review_emphasized(&space, phase), "{phase:?}");
            }
            assert!(workspace.ai_review_emphasized(&space, TaskPhase::ReviewReady));
            assert!(
                workspace.ai_review_emphasized(&space, TaskPhase::MergeReady),
                "まだ見ていない merge_ready はオレンジのまま"
            );
        });

        // 判定の行の無い返事（モデルが使えない警告だけ等）は、見終えたと数えない。
        cx.run_until_parked();
        workspace.update_in(cx, |workspace, _window, cx| {
            send_review(workspace, cx);
            review_and_reply(workspace, "Warning: The model is not supported.", cx);
            assert!(
                workspace.ai_review_emphasized(&space, TaskPhase::MergeReady),
                "判定の無い返事ではオレンジが残る"
            );
        });

        // レビューの途中で Task が作業に戻ったら、後から届いた古いレビューの結果では見終えたと数えない。
        cx.run_until_parked();
        workspace.update_in(cx, |workspace, _window, cx| {
            send_review(workspace, cx);
            // 担当のターンが始まった（notifications.rs の TurnStarted と同じ入口）。
            let index = workspace.session_index_for_space(&space).expect("Task");
            workspace.note_task_turn_started(index);
            workspace.transition_task_space(index, TaskPhase::Working, "test", None, cx);
            review_and_reply(workspace, "問題なし\nVERDICT: LGTM", cx);
            assert!(
                workspace.ai_review_emphasized(&space, TaskPhase::MergeReady),
                "作業に戻った後の変更はまだ見ていない"
            );
        });

        // 今の変更を見て判定まで返したら控えめに戻り、また作業に戻ればオレンジに戻る。結果を担当へ渡した
        // ターン（判定と説明だけ）は作業に数えない。
        cx.run_until_parked();
        workspace.update_in(cx, |workspace, _window, cx| {
            send_review(workspace, cx);
            review_and_reply(workspace, "問題なし\nVERDICT: LGTM", cx);
        });
        cx.run_until_parked();
        workspace.update_in(cx, |workspace, _window, _cx| {
            assert!(
                workspace.chrome.ai_review_handoff_turns.is_empty(),
                "渡したターンが始まったら印は外れる（後の本物のターンを取りこぼさない）"
            );
            assert!(
                !workspace.ai_review_emphasized(&space, TaskPhase::MergeReady),
                "見終えた merge_ready は控えめ"
            );
            assert!(
                workspace.ai_review_emphasized(&space, TaskPhase::ReviewReady),
                "review_ready は今までどおり常にオレンジ"
            );
            let index = workspace.session_index_for_space(&space).expect("Task");
            workspace.note_task_turn_started(index);
            assert!(workspace.ai_review_emphasized(&space, TaskPhase::MergeReady));
        });

        // 台帳に書けなかった回: 今の指摘に前の回数を付けない。次に書けた回は台帳の数（前の回数 + 1）。
        let before = ai_review_events(&storage, &space).len();
        assert!(before >= 1);
        workspace.update(cx, |workspace, _| {
            workspace.chrome.fail_ai_review_ledger_writes = true;
        });
        conclude(&workspace, &space, false, CHANGES_REPLY, cx);
        assert_eq!(ai_review_events(&storage, &space).len(), before, "書けていない");
        workspace.update_in(cx, |workspace, _window, _cx| {
            // ボタンの出る phase に戻してから読む（round_label と同じ）。
            let index = workspace.session_index_for_space(&space).expect("Task");
            workspace.project_sessions.projects[index].task_space.phase = TaskPhase::ReviewReady;
            workspace.load_ai_review_round_counts();
            let button = workspace.ai_review_button(&space, TaskPhase::ReviewReady);
            assert!(button.findings.is_some(), "指摘は出る");
            assert!(button.round.is_none(), "前の回数を付けない: {:?}", button.round);
            workspace.chrome.fail_ai_review_ledger_writes = false;
        });
        conclude(&workspace, &space, false, CHANGES_REPLY, cx);
        let third = round_label(&workspace, cx).expect("書けたら出る");
        assert_eq!(ai_review_events(&storage, &space).len(), before + 1);
        assert!(
            matches_template(&third, "fleet.ai_review_round")
                && third.contains(&(before + 1).to_string()),
            "{third}"
        );
        std::fs::remove_dir_all(&base).ok();
    }

    // ── 担当のスレッドと AI Review の往復（FLEET-V2 §4.6・R-039 の直し） ──

    /// 統合先 + Task 1 つ（未コミットの変更あり）の窓。Captain を任命した設定（エージェントは起動できない
    /// コマンド＝本物の CLI を起こさない）。git が無ければ `None`。
    fn owner_fixture<'a>(
        label: &str,
        cx: &'a mut gpui::TestAppContext,
    ) -> Option<(
        PathBuf,
        storage::Storage,
        Entity<Workspace>,
        &'a mut gpui::VisualTestContext,
        SpaceId,
    )> {
        let base = std::env::temp_dir().join(format!(
            "necoder_task_owner_{label}_{}",
            std::process::id()
        ));
        std::fs::remove_dir_all(&base).ok();
        std::fs::create_dir_all(base.join("repo")).expect("作業フォルダを作れる");
        let base = paths::canonicalize(&base).expect("正規化できる");
        let repo = base.join("repo");
        let task = base.join("repo-worktrees").join("loop");
        let git = |dir: &Path, args: &[&str]| {
            child_process::command("git")
                .current_dir(dir)
                .args(["-c", "user.email=t@t", "-c", "user.name=t"])
                .args(args)
                .output()
                .expect("git を起動できる")
        };
        if !git(&repo, &["init", "-q", "-b", "main"]).status.success() {
            return None;
        }
        std::fs::write(repo.join("a.txt"), "base\n").expect("書ける");
        git(&repo, &["add", "-A"]);
        git(&repo, &["commit", "-qm", "base"]);
        let added = git(
            &repo,
            &["worktree", "add", "-q", "-b", "task/loop", task.to_str().expect("パス")],
        );
        assert!(added.status.success(), "{added:?}");
        std::fs::write(task.join("bound.rs"), "fn bound() {}\n").expect("書ける");
        let settings_path = base.join("settings.json");
        std::fs::write(
            &settings_path,
            r#"{"onboarded":true,"agent_prewarm":false,"captain_agent":"Claude Code",
                "tier2_summaries":false,"agent_auto_name":false,
                "agent_servers":{"claude":{"type":"custom","command":"/nonexistent/necoder-test-agent"}}}"#,
        )
        .expect("設定を書ける");
        cx.update(|cx| settings::init(Some(settings_path), None, cx));
        let storage = storage::Storage::open(&base.join("necoder.db")).expect("台帳を開ける");
        let persistence = crate::persistence::WindowPersistence {
            storage: Some(storage.clone()),
            window_id: Some(format!("task-owner-{label}")),
        };
        let (workspace, cx) = cx.add_window_view(|_, cx| {
            Workspace::new(vec![repo.clone(), task.clone()], Theme::dark(), Some(persistence), cx)
        });
        cx.run_until_parked();
        let space = workspace.update(cx, |workspace, _| {
            for session in &mut workspace.project_sessions.sessions {
                session._watch = None;
                session._watch_pump = None;
            }
            workspace
                .project_sessions
                .projects
                .iter()
                .find(|slot| slot.worktree.root() == task.as_path())
                .expect("Task がレールにある")
                .task_space
                .id
                .clone()
        });
        Some((base, storage, workspace, cx, space))
    }

    /// 1 要求を IPC の入口へ渡して応答を受け取る（`necoder mcp` の `fleet_send` / `fleet_spawn_agent` と同じ中身）。
    fn ipc(
        workspace: &Entity<Workspace>,
        method: &str,
        params: serde_json::Value,
        cx: &mut gpui::VisualTestContext,
    ) -> serde_json::Value {
        let reply = workspace.update(cx, |workspace, cx| {
            workspace.test_control_request(method, params, cx)
        });
        cx.run_until_parked();
        reply.try_recv().expect("応答がある")
    }

    /// Task のパネル（担当と Captain の起こしたスレッドが並ぶ）。
    fn task_panel(workspace: &Workspace, space: &SpaceId) -> Entity<AgentPanel> {
        let index = workspace.session_index_for_space(space).expect("Task");
        workspace.project_sessions.sessions[index].fleet_agents[0].clone()
    }

    /// そのスレッドへ届いた文（送った物と、作業中で送信待ちに積まれた物）に `text` があるか。
    fn received(panel: &AgentPanel, thread: usize, text: &str) -> bool {
        let thread_id = panel.thread_id(thread).expect("id");
        panel
            .transcript_lines(thread, 500)
            .iter()
            .any(|(bullet, line)| bullet.as_ref() == "▸" && line.contains(text))
            || panel.has_queued_prompt(&thread_id, text)
    }

    /// R-039 の順序（担当の review_ready → Captain が `fleet_spawn_agent` → 人間が AI Review → 結果）で、Captain の
    /// 起こしたスレッドを人間が選択中にしたままでも、AI Review の結果と経緯の `owner_thread` は Task を作った時の
    /// 担当になる。`fleet_send` も選択中ではなく担当に届き、`fleet_spawn_agent` は選択中のタブを変えない。
    /// 往復中は Captain の 2 つの道具を断り（印の無い人間の CLI は通す）、往復の前と統合の後は通す。AI Review の
    /// 開始は台帳に `ai_review_started` で残る。
    #[gpui::test]
    fn the_review_loop_stays_with_the_recorded_owner_and_keeps_the_captain_out(
        cx: &mut gpui::TestAppContext,
    ) {
        let Some((base, storage, workspace, cx, space)) = owner_fixture("r039", cx) else {
            return;
        };
        // Task を作った時に necoder が起こしたスレッド = 担当（＋ Task と同じ経路）。
        let owner_id = workspace.update(cx, |workspace, cx| {
            let index = workspace.session_index_for_space(&space).expect("Task");
            workspace.spawn_task_owner(index, None, Some("境界を直して".to_string()), cx);
            workspace.known_task_owner(&space).expect("担当を記録する").to_string()
        });
        cx.run_until_parked();
        assert_eq!(
            storage.load_task_owner_thread(space.as_str()).unwrap().as_deref(),
            Some(owner_id.as_str()),
            "担当は DB に残る"
        );
        let panel = workspace.update(cx, |workspace, _| task_panel(workspace, &space));
        let owner = panel.read_with(cx, |panel, _| panel.thread_position(&owner_id).expect("担当"));

        // 1. 作業中の Task に Captain が fleet_spawn_agent（作業中なので通る）。選択中のタブは担当のまま。
        workspace.update(cx, |workspace, cx| {
            let index = workspace.session_index_for_space(&space).expect("Task");
            workspace.transition_task_space(index, TaskPhase::Working, "turn_started", None, cx);
        });
        let spawned = ipc(
            &workspace,
            "spawn_agent",
            serde_json::json!({ "task_id": space.as_str(), "prompt": "テストを書いて", "captain": true }),
            cx,
        );
        assert_eq!(spawned["ok"], true, "{spawned}");
        let helper = spawned["result"]["thread_index"].as_u64().expect("添字") as usize;
        panel.read_with(cx, |panel, _| {
            assert_ne!(helper, owner, "担当とは別のスレッド");
            assert_eq!(panel.active_thread(), owner, "fleet_spawn_agent は選択中のタブを変えない");
            assert!(received(panel, helper, "テストを書いて"));
        });

        // 2. 担当の review_ready（往復の前）。R-039 の 1 本目と同じく、ここで Captain がレビュー用のスレッドを
        // 起こそうとしても断る（AI Review を押す前でも）。
        workspace.update(cx, |workspace, cx| {
            let index = workspace.session_index_for_space(&space).expect("Task");
            workspace.transition_task_space(index, TaskPhase::ReviewReady, "turn_completed", None, cx);
        });
        cx.run_until_parked();
        let threads = panel.read_with(cx, |panel, _| panel.thread_count());
        let review_spawn = ipc(
            &workspace,
            "spawn_agent",
            serde_json::json!({ "task_id": space.as_str(), "prompt": "再レビューして", "captain": true }),
            cx,
        );
        assert_eq!(review_spawn["ok"], false, "{review_spawn}");
        assert!(
            matches_template(review_spawn["error"].as_str().expect("理由"), "ipc.err_review_ready_spawn"),
            "{review_spawn}"
        );
        panel.read_with(cx, |panel, _| assert_eq!(panel.thread_count(), threads, "断ったら起こさない"));
        workspace.read_with(cx, |workspace, _| {
            assert_eq!(workspace.known_task_owner(&space), Some(owner_id.as_str()), "起こしたスレッドは担当にならない");
        });

        // 人間が Captain の起こしたスレッドを選んだまま。fleet_send は担当へ届く。
        panel.update(cx, |panel, cx| panel.select_thread(helper, cx));
        let sent = ipc(
            &workspace,
            "send",
            serde_json::json!({ "task_id": space.as_str(), "message": "テストも足して", "captain": true }),
            cx,
        );
        assert_eq!(sent["ok"], true, "{sent}");
        assert_eq!(sent["result"]["thread_id"], owner_id.as_str());
        panel.read_with(cx, |panel, _| {
            assert!(received(panel, owner, "テストも足して"), "担当に届く");
            assert!(!received(panel, helper, "テストも足して"), "選択中のタブには届かない");
        });

        // 3. 人間が AI Review を押す（Captain の起こしたスレッドを選択中のまま）。開始は台帳に残る。
        workspace.update(cx, |workspace, cx| workspace.start_ai_review(space.clone(), cx));
        cx.run_until_parked();
        let started: Vec<String> = storage
            .load_task_events(space.as_str())
            .expect("台帳を読める")
            .into_iter()
            .filter(|event| event.kind == super::super::task_owner::AI_REVIEW_STARTED_EVENT)
            .map(|event| event.payload)
            .collect();
        assert_eq!(started.len(), 1, "{started:?}");
        assert!(started[0].contains("AI Review"), "レビュー担当の名前を残す: {started:?}");

        // 往復中: Captain の 2 つの道具は理由つきで断る（スレッドは増えない）。印の無い要求（人間の CLI）は通る。
        let threads = panel.read_with(cx, |panel, _| panel.thread_count());
        for (method, params) in [
            ("send", serde_json::json!({ "task_id": space.as_str(), "message": "断られる追撃", "captain": true })),
            ("spawn_agent", serde_json::json!({ "task_id": space.as_str(), "prompt": "もう一度レビュー", "captain": true })),
        ] {
            let refused = ipc(&workspace, method, params, cx);
            assert_eq!(refused["ok"], false, "{method}: {refused}");
            let reason = refused["error"].as_str().expect("理由");
            assert!(
                reason.contains(space.as_str()) && matches_template(reason, "ipc.err_ai_review_loop"),
                "{reason}"
            );
        }
        panel.read_with(cx, |panel, _| {
            assert_eq!(panel.thread_count(), threads, "断ったら起こさない");
            assert!(!received(panel, owner, "断られる追撃") && !received(panel, helper, "もう一度レビュー"));
        });
        let human = ipc(
            &workspace,
            "send",
            serde_json::json!({ "task_id": space.as_str(), "message": "人間の CLI から" }),
            cx,
        );
        assert_eq!(human["ok"], true, "{human}");

        // 4. 結果: 担当にだけ届き、経緯の owner_thread も担当。
        conclude(&workspace, &space, false, CHANGES_REPLY, cx);
        panel.read_with(cx, |panel, _| {
            assert!(received(panel, owner, "VERDICT: CHANGES"), "担当に届く");
            assert!(!received(panel, helper, "VERDICT: CHANGES"), "Captain の起こしたスレッドには届かない");
            assert_eq!(panel.active_thread(), helper, "表示中のタブは奪わない");
        });
        workspace.update(cx, |workspace, _| {
            let rounds = workspace.ai_review_rounds(&space);
            assert_eq!(
                rounds.last().expect("回").owner_thread().as_deref(),
                Some(owner_id.as_str())
            );
        });

        // 統合の後は通る。
        workspace.update(cx, |workspace, cx| {
            let index = workspace.session_index_for_space(&space).expect("Task");
            workspace.transition_task_space(index, TaskPhase::Integrated, "integrated", None, cx);
        });
        cx.run_until_parked();
        for (method, params) in [
            ("send", serde_json::json!({ "task_id": space.as_str(), "message": "後片付けして", "captain": true })),
            ("spawn_agent", serde_json::json!({ "task_id": space.as_str(), "captain": true })),
        ] {
            let passed = ipc(&workspace, method, params, cx);
            assert_eq!(passed["ok"], true, "{method}: {passed}");
        }
        assert!(!storage.ai_review_loop_active(space.as_str()).unwrap(), "統合で往復は終わる");
        std::fs::remove_dir_all(&base).ok();
    }

    /// 記録の無い古い Task（§4.6 の前に作った Task）: 最初に担当が要った時だけ前の選び方（選択中の普通のスレッド）で
    /// 決めて記録し、その後に選択中のタブが替わっても動かない。
    #[gpui::test]
    fn an_old_task_without_a_record_decides_its_owner_once(cx: &mut gpui::TestAppContext) {
        let Some((base, storage, workspace, cx, space)) = owner_fixture("legacy", cx) else {
            return;
        };
        assert_eq!(storage.load_task_owner_thread(space.as_str()).unwrap(), None);
        let panel = workspace.update(cx, |workspace, _| task_panel(workspace, &space));
        let (first, second) = panel.update(cx, |panel, cx| {
            let first = panel.new_thread_index(cx);
            let second = panel.new_thread_index(cx);
            panel.select_thread(first, cx);
            (first, second)
        });
        let first_id = panel.read_with(cx, |panel, _| panel.thread_id(first).expect("id").to_string());
        let decided = workspace.update(cx, |workspace, cx| {
            let index = workspace.session_index_for_space(&space).expect("Task");
            workspace.task_owner_thread(index, cx).map(|(_, thread)| thread)
        });
        assert_eq!(decided, Some(first), "1 回目は前の選び方（選択中の普通のスレッド）");
        assert_eq!(
            storage.load_task_owner_thread(space.as_str()).unwrap().as_deref(),
            Some(first_id.as_str()),
            "決めたら記録する"
        );
        panel.update(cx, |panel, cx| panel.select_thread(second, cx));
        let again = workspace.update(cx, |workspace, cx| {
            let index = workspace.session_index_for_space(&space).expect("Task");
            workspace.task_owner_thread(index, cx).map(|(_, thread)| thread)
        });
        assert_eq!(again, Some(first), "2 回目からは記録が正（選択中のタブに付いて行かない）");
        std::fs::remove_dir_all(&base).ok();
    }

    /// 空の担当（分解案の承認で起こした直後・最初の指示の前）: Captain の `fleet_spawn_agent` は担当を使い回さず
    /// 別のスレッドを起こす（Captain の依頼が担当に入らない・その後の AI Review の結果も混ざらない）。
    #[gpui::test]
    fn the_captain_never_reuses_an_empty_owner(cx: &mut gpui::TestAppContext) {
        let Some((base, _storage, workspace, cx, space)) = owner_fixture("empty_owner", cx) else {
            return;
        };
        let owner_id = workspace.update(cx, |workspace, cx| {
            let index = workspace.session_index_for_space(&space).expect("Task");
            workspace.spawn_task_owner(index, None, None, cx);
            workspace.known_task_owner(&space).expect("担当").to_string()
        });
        cx.run_until_parked();
        let spawned = ipc(
            &workspace,
            "spawn_agent",
            serde_json::json!({ "task_id": space.as_str(), "prompt": "再レビューして", "captain": true }),
            cx,
        );
        assert_eq!(spawned["ok"], true, "{spawned}");
        let helper = spawned["result"]["thread_index"].as_u64().expect("添字") as usize;
        let panel = workspace.update(cx, |workspace, _| task_panel(workspace, &space));
        panel.read_with(cx, |panel, _| {
            let owner = panel.thread_position(&owner_id).expect("担当");
            assert_ne!(helper, owner, "空の担当は使い回さない");
            assert!(panel.transcript_lines(owner, 10).is_empty(), "担当に Captain の依頼が入らない");
            assert!(received(panel, helper, "再レビューして"));
        });
        workspace.read_with(cx, |workspace, _| {
            assert_eq!(workspace.known_task_owner(&space), Some(owner_id.as_str()));
        });
        std::fs::remove_dir_all(&base).ok();
    }

    /// 担当の記録を DB から読めなかった時は「記録なし」と見なさない: 選択中のタブを担当に決めず、記録も上書きしない。
    /// 読めるようになれば記録どおりの担当に戻る。
    #[gpui::test]
    fn a_failed_owner_read_neither_guesses_nor_overwrites(cx: &mut gpui::TestAppContext) {
        let Some((base, storage, workspace, cx, space)) = owner_fixture("owner_read", cx) else {
            return;
        };
        let owner_id = workspace.update(cx, |workspace, cx| {
            let index = workspace.session_index_for_space(&space).expect("Task");
            workspace.spawn_task_owner(index, None, Some("境界を直して".to_string()), cx);
            workspace.known_task_owner(&space).expect("担当").to_string()
        });
        cx.run_until_parked();
        let panel = workspace.update(cx, |workspace, _| task_panel(workspace, &space));
        let other = panel.update(cx, |panel, cx| {
            let other = panel.new_thread_index(cx);
            panel.select_thread(other, cx);
            other
        });
        let owner_of = |workspace: &Entity<Workspace>, cx: &mut gpui::VisualTestContext| {
            workspace.update(cx, |workspace, cx| {
                let index = workspace.session_index_for_space(&space).expect("Task");
                workspace.task_owner_thread(index, cx).map(|(_, thread)| thread)
            })
        };
        workspace.update(cx, |workspace, _| {
            workspace.chrome.task_owner_threads.clear();
            workspace.chrome.fail_task_owner_reads = true;
        });
        assert_eq!(owner_of(&workspace, cx), None, "読めない時は担当を決めない");
        assert_eq!(
            storage.load_task_owner_thread(space.as_str()).unwrap().as_deref(),
            Some(owner_id.as_str()),
            "本来の担当を上書きしない"
        );
        workspace.update(cx, |workspace, _| workspace.chrome.fail_task_owner_reads = false);
        let owner = panel.read_with(cx, |panel, _| panel.thread_position(&owner_id).expect("担当"));
        assert_ne!(owner, other);
        assert_eq!(owner_of(&workspace, cx), Some(owner), "読めれば記録どおり");
        std::fs::remove_dir_all(&base).ok();
    }

    /// 開いていない Task を GUI 経由の CLI（`update_task`）で統合したら、覚えていた往復も終わり、Captain の道具が
    /// 断られ続けない。
    #[gpui::test]
    fn integrating_a_closed_task_through_the_gui_ends_its_review_loop(
        cx: &mut gpui::TestAppContext,
    ) {
        let Some((base, storage, workspace, cx, space)) = owner_fixture("closed_loop", cx) else {
            return;
        };
        let repository = workspace.read_with(cx, |workspace, _| {
            let index = workspace.session_index_for_space(&space).expect("Task");
            workspace.project_sessions.projects[index].repository_key().to_string()
        });
        storage
            .upsert_task_space(&storage::TaskSpaceRecord {
                id: "space-closed".into(),
                repository_id: repository,
                root: base.join("repo-worktrees/closed"),
                branch: Some("task/closed".into()),
                title: "閉じた Task".into(),
                kind: SpaceKind::Task,
                phase: TaskPhase::MergeReady,
                base_oid: None,
                head_oid: None,
                result_summary: None,
                depends_on: Vec::new(),
                parent: None,
                created_at: 1,
                updated_at: 1,
            })
            .expect("台帳に書ける");
        let closed = SpaceId("space-closed".to_string());
        let refused = |workspace: &Entity<Workspace>, cx: &mut gpui::VisualTestContext| {
            workspace.update(cx, |workspace, _| workspace.captain_tool_refusal("space-closed").is_some())
        };
        workspace.update(cx, |workspace, _| workspace.start_ai_review_loop(&closed));
        assert!(refused(&workspace, cx), "往復中は断る");
        let integrated = ipc(
            &workspace,
            "update_task",
            serde_json::json!({ "task_id": "space-closed", "phase": "integrated" }),
            cx,
        );
        assert_eq!(integrated["ok"], true, "{integrated}");
        assert!(!storage.ai_review_loop_active("space-closed").unwrap());
        assert!(!refused(&workspace, cx), "統合の後は通す（覚えていた値を残さない）");
        std::fs::remove_dir_all(&base).ok();
    }

    /// 開いていない Task への Captain の `fleet_spawn_agent`: 台帳を読んでいる間に往復が始まったら、開く前に断る。
    #[gpui::test]
    fn a_spawn_for_a_closed_task_checks_the_loop_again_after_loading(
        cx: &mut gpui::TestAppContext,
    ) {
        let Some((base, storage, workspace, cx, space)) = owner_fixture("spawn_race", cx) else {
            return;
        };
        let repo = base.join("repo");
        let later = base.join("repo-worktrees").join("later");
        let added = child_process::command("git")
            .current_dir(&repo)
            .args(["worktree", "add", "-q", "-b", "task/later", later.to_str().expect("パス")])
            .output()
            .expect("git を起動できる");
        assert!(added.status.success(), "{added:?}");
        let later = paths::canonicalize(&later).expect("worktree がある");
        let id = project::stable_worktree_id_on(host::LocalHost::shared().as_ref(), &later);
        let repository = workspace.read_with(cx, |workspace, _| {
            let index = workspace.session_index_for_space(&space).expect("Task");
            workspace.project_sessions.projects[index].repository_key().to_string()
        });
        storage
            .upsert_task_space(&storage::TaskSpaceRecord {
                id: id.clone(),
                repository_id: repository,
                root: later.clone(),
                branch: Some("task/later".into()),
                title: "後の Task".into(),
                kind: SpaceKind::Task,
                phase: TaskPhase::Working,
                base_oid: None,
                head_oid: None,
                result_summary: None,
                depends_on: Vec::new(),
                parent: None,
                created_at: 1,
                updated_at: 1,
            })
            .expect("台帳に書ける");
        // 要求は最初の判定を通り、台帳を読みに行く。その間に人間が AI Review を押した。
        let reply = workspace.update(cx, |workspace, cx| {
            let reply = workspace.test_control_request(
                "spawn_agent",
                serde_json::json!({ "task_id": id, "prompt": "再レビューして", "captain": true }),
                cx,
            );
            workspace.start_ai_review_loop(&SpaceId(id.clone()));
            reply
        });
        cx.run_until_parked();
        let response = reply.try_recv().expect("応答がある");
        assert_eq!(response["ok"], false, "{response}");
        assert!(
            matches_template(response["error"].as_str().expect("理由"), "ipc.err_ai_review_loop"),
            "{response}"
        );
        workspace.read_with(cx, |workspace, _| {
            assert!(workspace.session_index_by_task(&id).is_none(), "断ったら開かない");
        });
        std::fs::remove_dir_all(&base).ok();
    }

    /// AI Review を一度も押していなくても、レビュー待ち・統合待ち（review_ready / merge_ready）の Task への Captain の
    /// `fleet_spawn_agent` は理由つきで断る（開いている Task は今の phase・開いていない Task は台帳の phase）。
    /// working・changes_requested・blocked へは通す。印の無い人間の CLI は phase によらず通す。
    #[gpui::test]
    fn the_captain_adds_no_agent_to_a_task_waiting_for_review(cx: &mut gpui::TestAppContext) {
        let Some((base, storage, workspace, cx, space)) = owner_fixture("review_ready_spawn", cx) else {
            return;
        };
        workspace.update(cx, |workspace, cx| {
            let index = workspace.session_index_for_space(&space).expect("Task");
            workspace.spawn_task_owner(index, None, Some("境界を直して".to_string()), cx);
        });
        cx.run_until_parked();
        let spawn = |workspace: &Entity<Workspace>, task_id: &str, captain: bool, cx: &mut gpui::VisualTestContext| {
            ipc(
                workspace,
                "spawn_agent",
                serde_json::json!({ "task_id": task_id, "captain": captain }),
                cx,
            )
        };
        let set_phase = |workspace: &Entity<Workspace>, phase: TaskPhase, cx: &mut gpui::VisualTestContext| {
            workspace.update(cx, |workspace, cx| {
                let index = workspace.session_index_for_space(&space).expect("Task");
                workspace.transition_task_space(index, phase, "turn_completed", None, cx);
            });
            cx.run_until_parked();
        };
        for phase in [TaskPhase::ReviewReady, TaskPhase::MergeReady] {
            set_phase(&workspace, phase, cx);
            let refused = spawn(&workspace, space.as_str(), true, cx);
            assert_eq!(refused["ok"], false, "{phase:?}: {refused}");
            let reason = refused["error"].as_str().expect("理由");
            assert!(
                reason.contains(space.as_str()) && matches_template(reason, "ipc.err_review_ready_spawn"),
                "{reason}"
            );
            let human = spawn(&workspace, space.as_str(), false, cx);
            assert_eq!(human["ok"], true, "人間の CLI は通す: {human}");
        }
        for phase in [TaskPhase::Working, TaskPhase::ChangesRequested, TaskPhase::Blocked] {
            set_phase(&workspace, phase, cx);
            let passed = spawn(&workspace, space.as_str(), true, cx);
            assert_eq!(passed["ok"], true, "{phase:?}: {passed}");
        }
        // 開いていない Task は台帳の phase で見る。
        let repository = workspace.read_with(cx, |workspace, _| {
            let index = workspace.session_index_for_space(&space).expect("Task");
            workspace.project_sessions.projects[index].repository_key().to_string()
        });
        storage
            .upsert_task_space(&storage::TaskSpaceRecord {
                id: "space-waiting".into(),
                repository_id: repository,
                root: base.join("repo-worktrees/waiting"),
                branch: Some("task/waiting".into()),
                title: "レビュー待ちの閉じた Task".into(),
                kind: SpaceKind::Task,
                phase: TaskPhase::ReviewReady,
                base_oid: None,
                head_oid: None,
                result_summary: None,
                depends_on: Vec::new(),
                parent: None,
                created_at: 1,
                updated_at: 1,
            })
            .expect("台帳に書ける");
        let closed = spawn(&workspace, "space-waiting", true, cx);
        assert_eq!(closed["ok"], false, "{closed}");
        assert!(
            matches_template(closed["error"].as_str().expect("理由"), "ipc.err_review_ready_spawn"),
            "{closed}"
        );
        workspace.read_with(cx, |workspace, _| {
            assert!(workspace.session_index_by_task("space-waiting").is_none(), "断ったら開かない");
        });
        std::fs::remove_dir_all(&base).ok();
    }
}
