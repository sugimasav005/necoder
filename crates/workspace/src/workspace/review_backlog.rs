//! 範囲外の指摘の置き場（FLEET-V2 §4.6）: AI Review の指摘のうち、担当が「妥当だがこの Task の範囲外」と
//! 判定した物を DB の `review_backlog` に蓄え、Captain が次の Task を提案する時の素にする。
//!
//! - 拾うのは**担当の判定**（necoder が結果を渡した文への、走り切った返事・`ai_review_history.rs` の `absorb`）の、
//!   **決まった見出しで始まる行だけ**（`fleet.ai_review_backlog_heading`・1 件 1 行・`<見出し> <要点> — <理由>`）。
//!   §4.5 の「担当の文章を解析しない」は書き方を決めていない本文の話で、ここは書き方を決めた行だけを読む
//! - 同じ Task の同じ要点は重ねない（storage が要点の鍵で見分ける）。台帳（`task_events`）には全文を入れない
//! - 次の回の AI Review の依頼には「範囲外として見送り済み」を足し、同じ指摘を繰り返させない
//! - Captain は範囲外の指摘のたびには起こさない。Task が integrated になった知らせに件数の 1 行を同乗させ、
//!   中身は Captain 版の MCP の `fleet_backlog` で読む。分解案の行に置き場の id（`backlog_ids`）を付けると `proposed`
//! - 人間は Fleet のブリッジの「見送り」で一覧を見て `dismissed` にできる（UI-SPEC §11）
use crate::workspace::*;
use storage::{BacklogRecord, BacklogStatus, NewBacklogItem};

/// 経緯に入れる「見送り済み」の上限（件）。それより多ければ新しい方を残し、省いた数を書く。
const DEFERRED_SECTION_MAX_ITEMS: usize = 40;
/// 1 件の要点・理由の上限（文字）。担当がうっかり長く書いても依頼を膨らませない。
const DEFERRED_TEXT_MAX_CHARS: usize = 300;

/// 範囲外の行の見出し（全ロケールの物・末尾の `:` / `：` を除いた形）。担当が別の言語で答えても拾う。
fn backlog_headings() -> Vec<String> {
    i18n::available_locales()
        .into_iter()
        .filter_map(|locale| i18n::translate_in(locale, "fleet.ai_review_backlog_heading"))
        .map(|heading| heading.trim().trim_end_matches([':', '：']).trim_end().to_string())
        .filter(|heading| !heading.is_empty())
        .collect()
}

/// 担当の判定から範囲外の行 `(要点, 理由)` を拾う（純粋関数）。見出しで始まる行だけで、箇条書きの印・強調の `**`・
/// 囲みの `` ` `` は前後から外す。要点と理由は `—`（無ければ ` -- ` / ` - `）で分ける。要点の無い行は拾わない。
pub(crate) fn parse_backlog_lines(judgement: &str) -> Vec<(String, String)> {
    let headings = backlog_headings();
    let decoration: &[char] = &['*', '`', '_', ' ', '\t'];
    let mut found = Vec::new();
    for line in judgement.lines() {
        let line = line
            .trim()
            .trim_start_matches(['-', '*', '•', '・', '>', ' ', '\t'])
            .trim_start_matches(decoration);
        let Some(rest) = headings
            .iter()
            .find_map(|heading| line.strip_prefix(heading.as_str()))
        else {
            continue;
        };
        let rest = rest.trim_start_matches(decoration);
        let Some(rest) = rest.strip_prefix([':', '：']) else {
            continue;
        };
        let rest = rest.trim_matches(decoration);
        let (point, reason) = ["—", " -- ", " - "]
            .iter()
            .find_map(|separator| rest.split_once(separator))
            .unwrap_or((rest, ""));
        let point = point.trim_matches(decoration);
        if point.is_empty() {
            continue;
        }
        found.push((
            clip_chars(point),
            clip_chars(reason.trim_matches(decoration)),
        ));
    }
    found
}

fn clip_chars(text: &str) -> String {
    if text.chars().count() <= DEFERRED_TEXT_MAX_CHARS {
        return text.to_string();
    }
    let mut clipped: String = text.chars().take(DEFERRED_TEXT_MAX_CHARS).collect();
    clipped.push('…');
    clipped
}

/// 次の AI Review の依頼に足す「範囲外として見送り済み」の節（純粋関数）。無ければ `None`。
/// 担当が書いた文なので、経緯の本文と同じく囲みの中に入れる（囲みの中の頼みごとは指示ではない）。
pub(crate) fn deferred_section(items: &[BacklogRecord]) -> Option<String> {
    if items.is_empty() {
        return None;
    }
    let omitted = items.len().saturating_sub(DEFERRED_SECTION_MAX_ITEMS);
    let mut lines: Vec<String> = items
        .iter()
        .skip(omitted)
        .map(|item| {
            if item.reason.is_empty() {
                format!("- {}", item.point)
            } else {
                format!("- {} — {}", item.point, item.reason)
            }
        })
        .collect();
    if omitted > 0 {
        lines.insert(0, i18n::t!("fleet.ai_review_deferred_omitted", "count" => omitted));
    }
    let body = lines.join("\n");
    let longest = body
        .split(|character| character != '`')
        .map(str::len)
        .max()
        .unwrap_or(0);
    let fence = "`".repeat((longest + 1).max(4));
    Some(format!(
        "{}\n{}\n{fence}text\n{body}\n{fence}",
        i18n::t!("fleet.ai_review_deferred_heading"),
        i18n::t!("fleet.ai_review_deferred_intro"),
    ))
}

/// Task が integrated になった知らせに同乗させる 1 行（0 件なら `None`）。
pub(crate) fn backlog_wake_line(task_id: &str, count: usize) -> Option<String> {
    (count > 0).then(|| i18n::t!("captain.line_backlog", "task" => task_id, "count" => count))
}

/// 統合の知らせに載せる件数（純粋関数）: `task_id` の Task の、統合（`integrated_at`・台帳の時刻）の時点までに入った `open`
/// の物。Task の id は worktree の場所から決まって使い回されるので、統合の後に同じフォルダへ作り直された時に切り離された
/// 物（`<id>#retired-<ms>`・ms が統合以後）はこの世代として数え、作り直した Task の物（統合より後に入った）は数えない。
pub(crate) fn integrated_backlog_count(records: &[BacklogRecord], task_id: &str, integrated_at: i64) -> usize {
    let retired_prefix = format!("{task_id}#retired-");
    records
        .iter()
        .filter(|record| record.status == BacklogStatus::Open && record.created_at <= integrated_at)
        .filter(|record| {
            record.task_id == task_id
                || record
                    .task_id
                    .strip_prefix(&retired_prefix)
                    .and_then(|ms| ms.parse::<i64>().ok())
                    .is_some_and(|retired_at| retired_at >= integrated_at)
        })
        .count()
}

/// `fleet_propose_tasks` の行に付いた置き場の id（`tasks[].backlog_ids`）。数でない物があれば断る
/// （エラー文はそのまま Captain へ返る）。重なりは 1 つにする。
pub fn proposed_backlog_ids(arguments: &serde_json::Value) -> Result<Vec<i64>, String> {
    let mut ids = Vec::new();
    let rows = arguments
        .get("tasks")
        .and_then(serde_json::Value::as_array)
        .into_iter()
        .flatten();
    for (index, row) in rows.enumerate() {
        let Some(values) = row.get("backlog_ids") else {
            continue;
        };
        let Some(values) = values.as_array() else {
            return Err(i18n::t!("captain.proposal_err_backlog_ids", "row" => index + 1));
        };
        for value in values {
            let Some(id) = value.as_i64() else {
                return Err(i18n::t!("captain.proposal_err_backlog_ids", "row" => index + 1));
            };
            if !ids.contains(&id) {
                ids.push(id);
            }
        }
    }
    Ok(ids)
}

/// 置き場の 1 件を Captain へ渡す形（`fleet_backlog`）。
pub fn backlog_json(record: &BacklogRecord) -> serde_json::Value {
    serde_json::json!({
        "id": record.id,
        "task_id": record.task_id,
        "task_title": record.task_title,
        "point": record.point,
        "reason": record.reason,
        "status": record.status.as_str(),
        "created_at": record.created_at,
    })
}

impl Workspace {
    /// 担当の判定が新しく入った（`note_ai_review_exchanges` から）。範囲外の行を置き場へ入れる。
    pub(crate) fn note_review_backlog(&mut self, session_index: usize, judgements: &[String], cx: &mut Context<Self>) {
        let Some(slot) = self.project_sessions.projects.get(session_index) else {
            return;
        };
        let items: Vec<NewBacklogItem> = judgements
            .iter()
            .flat_map(|judgement| parse_backlog_lines(judgement))
            .map(|(point, reason)| NewBacklogItem {
                repository_id: slot.repository_key().to_string(),
                task_id: slot.task_space.id.0.clone(),
                task_title: slot.task_space.title.to_string(),
                point,
                reason,
            })
            .collect();
        if items.is_empty() {
            return;
        }
        let repository = items[0].repository_id.clone();
        let Some(storage) = self.persistence.storage.as_ref() else {
            return;
        };
        // 経緯の保存（`save_ai_review_round`）と同じく、その場で書く（次の AI Review がすぐ読む）。
        match storage.insert_review_backlog(&items) {
            Ok(0) => {}
            Ok(_) => {
                self.refresh_review_backlog(&repository);
                cx.notify();
            }
            Err(error) => eprintln!("範囲外の指摘を置き場に入れられない: {error:#}"),
        }
    }

    /// Task の置き場（状態を問わない・次の AI Review の「見送り済み」）。読めなければ空（依頼は止めない）。
    pub(crate) fn task_review_backlog(&self, space: &SpaceId) -> Vec<BacklogRecord> {
        let Some(storage) = self.persistence.storage.as_ref() else {
            return Vec::new();
        };
        storage.load_task_review_backlog(space.as_str()).unwrap_or_else(|error| {
            eprintln!("範囲外の指摘を読めない: {error:#}");
            Vec::new()
        })
    }

    /// リポジトリの `open` の置き場（Fleet の一覧・古い順）。描画から呼ぶので、窓が覚えている物を返す
    /// （置き場が変わった時に [`Self::refresh_review_backlog`] が読み直す）。
    pub(crate) fn open_review_backlog(&self, repository: &str) -> &[BacklogRecord] {
        self.chrome
            .review_backlog
            .get(repository)
            .map(Vec::as_slice)
            .unwrap_or_default()
    }

    /// 一覧の素を DB から読み直す（Fleet の一覧を開いた時・置き場が変わった時）。
    pub(crate) fn refresh_review_backlog(&mut self, repository: &str) {
        let Some(storage) = self.persistence.storage.as_ref() else {
            return;
        };
        match storage.load_review_backlog(repository, Some(BacklogStatus::Open)) {
            Ok(records) => {
                self.chrome
                    .review_backlog
                    .insert(repository.to_string(), records);
            }
            Err(error) => eprintln!("範囲外の指摘の一覧を読めない: {error:#}"),
        }
    }

    /// 開いている統合先のリポジトリの一覧を読み直す（起動時・ブリッジの「見送り N」の件数）。
    pub(crate) fn refresh_review_backlogs(&mut self) {
        let mut repositories: Vec<String> = self
            .project_sessions
            .projects
            .iter()
            .filter(|slot| slot.task_space.is_integration())
            .map(|slot| slot.repository_key().to_string())
            .collect();
        repositories.dedup();
        for repository in repositories {
            self.refresh_review_backlog(&repository);
        }
    }

    /// ブリッジのサイドペイン「範囲外の指摘」（UI-SPEC §11）。元の Task ごとの塊を新しい塊が上の順で、塊の中は入った順。
    /// 1 件 = 要点 / 理由の 2 段と右上の「不要」（確認なし・その場で消える）。色相は塊の `●`（元の Task の色）だけ。
    pub(super) fn render_review_backlog(&self, session_index: usize, cx: &mut Context<Self>) -> gpui::AnyElement {
        let theme = &self.theme;
        let repository = self.project_sessions.projects[session_index].repository_key().to_string();
        let records = self.open_review_backlog(&repository);
        let mut list = div().id("review-backlog").size_full().overflow_y_scroll().p(px(12.)).flex().flex_col().gap(px(14.));
        if records.is_empty() {
            return list
                .child(div().text_size(px(12.)).text_color(theme.fg2).child(SharedString::from(i18n::t!("fleet.backlog_empty"))))
                .into_any_element();
        }
        let mut groups: Vec<(&str, Vec<&BacklogRecord>)> = Vec::new();
        for record in records {
            match groups.iter_mut().find(|(task, _)| *task == record.task_id) {
                Some((_, items)) => items.push(record),
                None => groups.push((record.task_id.as_str(), vec![record])),
            }
        }
        let newest = |items: &[&BacklogRecord]| items.iter().map(|record| record.created_at).max().unwrap_or(0);
        groups.sort_by_key(|(_, items)| std::cmp::Reverse(newest(items)));
        for (task, items) in groups {
            let color = self
                .project_sessions
                .projects
                .iter()
                .find(|slot| slot.task_space.id.as_str() == task)
                .map_or(theme.fg2, |slot| slot.color);
            let mut group = div().flex().flex_col().gap(px(6.)).child(
                div().flex().items_center().gap(px(6.))
                    .child(div().flex_none().size(px(6.)).rounded_full().bg(color))
                    .child(div().flex_1().min_w_0().overflow_hidden().whitespace_nowrap().text_ellipsis()
                        .text_size(px(11.)).font_weight(FontWeight::MEDIUM).text_color(theme.fg1)
                        .child(SharedString::from(items[0].task_title.clone())))
                    .child(div().flex_none().text_size(px(10.)).text_color(theme.fg2)
                        .child(agent_panel::relative_time_label(newest(&items)))),
            );
            for record in items {
                let id = record.id;
                let repository = repository.clone();
                let mut text = div().flex_1().min_w_0().flex().flex_col().gap(px(2.))
                    .child(div().text_size(px(12.)).text_color(theme.fg0).child(SharedString::from(record.point.clone())));
                if !record.reason.is_empty() {
                    text = text.child(div().id(("backlog-reason", usize::try_from(id).unwrap_or_default()))
                        .text_size(px(10.5)).text_color(theme.fg2).line_clamp(2).text_ellipsis()
                        .child(SharedString::from(record.reason.clone()))
                        .tooltip(Tooltip::text(record.reason.clone(), theme.clone())));
                }
                group = group.child(
                    div().pl(px(12.)).flex().items_start().gap(px(8.)).child(text).child(
                        div().id(("backlog-dismiss", usize::try_from(id).unwrap_or_default()))
                            .flex_none().px(px(5.)).py(px(1.)).rounded(px(4.))
                            .text_size(px(10.)).text_color(theme.fg2)
                            .hover(|style| style.bg(theme.bg2).text_color(theme.fg0))
                            .cursor_pointer()
                            .tooltip(Tooltip::text(i18n::t!("fleet.backlog_dismiss_tip"), theme.clone()))
                            .child(SharedString::from(i18n::t!("fleet.backlog_dismiss")))
                            .on_mouse_down(MouseButton::Left, cx.listener(move |this, _, _, cx| {
                                this.dismiss_review_backlog(&repository, id, cx);
                            })),
                    ),
                );
            }
            list = list.child(group);
        }
        list.into_any_element()
    }

    /// 人間が一覧で「不要」を押した。`dismissed` にして一覧から外す。
    pub(crate) fn dismiss_review_backlog(&mut self, repository: &str, id: i64, cx: &mut Context<Self>) {
        let Some(storage) = self.persistence.storage.clone() else {
            return;
        };
        match storage.resolve_review_backlog(repository, &[id], BacklogStatus::Dismissed) {
            Ok(_) => {
                self.refresh_review_backlog(repository);
                cx.notify();
            }
            Err(error) => {
                let accent = self.accent();
                self.push_toast(
                    SharedString::from(i18n::t!("fleet.backlog_dismiss_failed", "error" => format!("{error:#}"))),
                    accent,
                    cx,
                );
            }
        }
    }

    /// 同じフォルダに新しい Task を作った（`forget_ai_review_history` から）。Task の id は worktree の場所から
    /// 決まるので、前の Task の置き場を新しい Task の物と数えないよう切り離す（置き場そのものは残す）。
    pub(crate) fn retire_task_review_backlog(&mut self, space: &SpaceId) {
        let Some(storage) = self.persistence.storage.as_ref() else {
            return;
        };
        if let Err(error) = storage.retire_task_review_backlog(space.as_str()) {
            eprintln!("前の Task の範囲外の指摘を切り離せない: {error:#}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn heading(locale: &str) -> String {
        i18n::translate_in(locale, "fleet.ai_review_backlog_heading").expect("見出しがある")
    }

    /// 見出しの行だけを 1 件 1 行で拾う。箇条書きの印・強調は外し、どのロケールの見出しでも拾う。
    #[test]
    fn only_the_heading_lines_become_backlog_items() {
        let ja = heading("ja");
        let en = heading("en");
        let judgement = format!(
            "1. 境界の誤り: 直すべき\n2. ログの書式: 妥当だが範囲外\n3. 名前: 不要\n\n\
             {ja} ログの書式を揃える — この Task は速度の話\n\
             - **{ja}** 設定の既定値を見直す — 別の機能\n\
             {en} Retry on timeout\n\
             {ja}\n\
             範囲外の話は以上です\n\
             ```\n{ja} 囲みの中でも 1 行ずつ — 拾う\n```"
        );
        assert_eq!(
            parse_backlog_lines(&judgement),
            [
                ("ログの書式を揃える".to_string(), "この Task は速度の話".to_string()),
                ("設定の既定値を見直す".to_string(), "別の機能".to_string()),
                ("Retry on timeout".to_string(), String::new()),
                ("囲みの中でも 1 行ずつ".to_string(), "拾う".to_string()),
            ]
        );
        assert!(parse_backlog_lines("1 は直すべき。2 は範囲外なので後で").is_empty());
    }

    /// 見送り済みの節は担当の文を囲みに入れ、多すぎれば新しい方を残す。
    #[test]
    fn the_deferred_section_quotes_the_items() {
        assert_eq!(deferred_section(&[]), None);
        let record = |point: &str, reason: &str| BacklogRecord {
            id: 1,
            repository_id: "repo".into(),
            task_id: "task".into(),
            task_title: "題名".into(),
            point: point.into(),
            reason: reason.into(),
            status: BacklogStatus::Dismissed,
            created_at: 0,
        };
        let section = deferred_section(&[record("```ログ", "別の話"), record("設定", "")]).expect("節");
        assert!(section.contains("````text\n- ```ログ — 別の話\n- 設定\n````"), "{section}");
        let many: Vec<_> = (0..45).map(|number| record(&format!("要点{number}"), "")).collect();
        let section = deferred_section(&many).expect("節");
        assert!(!section.contains("要点4\n") && section.contains("要点44"), "{section}");
    }

    /// 分解案の行の置き場の id: 無ければ空・数でなければ断る・重なりは 1 つ。
    #[test]
    fn proposed_backlog_ids_are_numbers() {
        let ids = proposed_backlog_ids(&serde_json::json!({ "tasks": [
            { "title": "a", "backlog_ids": [3, 5] },
            { "title": "b" },
            { "title": "c", "backlog_ids": [5, 7] }
        ] }));
        assert_eq!(ids, Ok(vec![3, 5, 7]));
        assert!(proposed_backlog_ids(&serde_json::json!({ "tasks": [ { "backlog_ids": ["3"] } ] })).is_err());
        assert!(proposed_backlog_ids(&serde_json::json!({ "tasks": [ { "backlog_ids": 3 } ] })).is_err());
    }

    /// 人間の「不要」（Fleet の一覧のボタンが呼ぶ操作）: `dismissed` になり、窓の一覧からも Captain の `open` からも外れる。
    /// 別のリポジトリの id では何も変えない。
    #[gpui::test]
    fn dismissing_removes_the_item_from_the_list(cx: &mut gpui::TestAppContext) {
        let root = std::env::temp_dir().join(format!("necoder_backlog_dismiss_{}", std::process::id()));
        std::fs::remove_dir_all(&root).ok();
        let project = root.join("repo");
        std::fs::create_dir_all(&project).expect("作業フォルダを作れる");
        let settings_path = root.join("settings.json");
        std::fs::write(&settings_path, r#"{"onboarded":true,"agent_prewarm":false}"#).expect("設定を書ける");
        cx.update(|cx| settings::init(Some(settings_path), None, cx));
        let storage = storage::Storage::open(&root.join("necoder.db")).expect("DB を開ける");
        let persistence = crate::persistence::WindowPersistence {
            storage: Some(storage.clone()),
            window_id: Some("backlog".to_string()),
        };
        let (workspace, cx) = cx.add_window_view(|_window, cx| {
            Workspace::new(vec![project.clone()], Theme::dark(), Some(persistence), cx)
        });
        cx.run_until_parked();
        let item = |repository: &str, point: &str| NewBacklogItem {
            repository_id: repository.into(),
            task_id: "task-a".into(),
            task_title: "境界".into(),
            point: point.into(),
            reason: "範囲外".into(),
        };
        storage
            .insert_review_backlog(&[item("repo", "ログ"), item("repo", "設定"), item("other", "別")])
            .expect("入る");
        let other = storage.load_review_backlog("other", None).expect("読める")[0].id;
        let shown = |workspace: &Workspace| -> Vec<String> {
            workspace
                .open_review_backlog("repo")
                .iter()
                .map(|record| record.point.clone())
                .collect()
        };
        workspace.update(cx, |workspace, cx| {
            workspace.refresh_review_backlog("repo");
            assert_eq!(shown(workspace), ["ログ", "設定"]);
            let first = workspace.open_review_backlog("repo")[0].id;
            workspace.dismiss_review_backlog("repo", first, cx);
            assert_eq!(shown(workspace), ["設定"], "その場で一覧から外れる");
            workspace.dismiss_review_backlog("repo", other, cx);
        });
        let open: Vec<String> = storage
            .load_review_backlog("repo", Some(BacklogStatus::Open))
            .expect("読める")
            .into_iter()
            .map(|record| record.point)
            .collect();
        assert_eq!(open, ["設定"], "Captain の fleet_backlog からも外れる");
        let statuses: Vec<_> = storage
            .load_review_backlog("repo", None)
            .expect("読める")
            .into_iter()
            .map(|record| record.status)
            .collect();
        assert_eq!(statuses, [BacklogStatus::Dismissed, BacklogStatus::Open]);
        assert_eq!(
            storage.load_review_backlog("other", None).expect("読める")[0].status,
            BacklogStatus::Open,
            "別のリポジトリの物は変えない"
        );
        std::fs::remove_dir_all(&root).ok();
    }

    /// 統合の件数はその世代の物だけ: 統合の後に作り直して切り離された物は数え、作り直した Task の物・前の世代の物・
    /// open でない物は数えない。
    #[test]
    fn the_integrated_count_belongs_to_the_integrated_generation() {
        let record = |task_id: &str, created_at: i64, status: BacklogStatus| BacklogRecord {
            id: 1,
            repository_id: "repo".into(),
            task_id: task_id.into(),
            task_title: "題名".into(),
            point: "要点".into(),
            reason: String::new(),
            status,
            created_at,
        };
        let records = [
            record("task-a", 100, BacklogStatus::Open),
            record("task-a#retired-250", 110, BacklogStatus::Open),
            record("task-a#retired-90", 50, BacklogStatus::Open),
            record("task-a", 300, BacklogStatus::Open),
            record("task-a#retired-250", 120, BacklogStatus::Dismissed),
            record("task-ab", 100, BacklogStatus::Open),
        ];
        // 統合が 200: 切り離される前の 100 と、統合の後（250）に切り離された 110。
        assert_eq!(integrated_backlog_count(&records, "task-a", 200), 1 + 1);
        // 統合が 400: task-a のままの物（100・300）だけ。統合より前（250）に切り離された物は前の世代。
        assert_eq!(integrated_backlog_count(&records, "task-a", 400), 2);
    }

    /// 統合の知らせの行は 1 件以上の時だけ。
    #[test]
    fn the_wake_line_only_appears_with_items() {
        assert_eq!(backlog_wake_line("task-a", 0), None);
        let line = backlog_wake_line("task-a", 2).expect("行");
        assert!(line.contains("task-a") && line.contains('2') && line.contains("fleet_backlog"), "{line}");
    }
}
