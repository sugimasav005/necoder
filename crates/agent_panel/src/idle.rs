//! idle — **使っていないスレッドのエージェントを止める**（idle メモリ予算の回収弁）。
//!
//! エージェントは 1 本で 350〜700 MB を握る（実測 2026-09-19: `npm exec` のラッパー 48 MB +
//! アダプタの node 65 MB + claude 本体 230〜570 MB）。しかも一度起こすとスレッドを閉じるまで
//! 生き続けるので、開きっぱなしのスレッドが 20 本ある窓では necoder 本体 291 MB に対して
//! エージェントが 7.8 GB を握っていた。
//!
//! 止めても会話は失われない — 次の送信で `session/load` が同じ会話を引き継ぐ（復帰の代償は
//! 初回応答が数秒遅れることだけ）。だから止めてよいのは**会話を引き継げるスレッドだけ**:
//! エージェントが `loadSession` を広告していて、セッション id を控えてある場合。
//!
//! 常時回る時計は持たない。セッションが立った時とターンが終わった時に一発のタイマーを仕掛け、
//! 猶予が明けた時点でまだ使っていなければそこで止める（何も起きていない間は CPU を使わない）。
//!
//! **バックグラウンドのジョブを待っているスレッド**（[`background_jobs`]）は、止めるとジョブの終わりの
//! 知らせが届かなくなる。だから:
//! - ジョブの無いスレッドは今までどおり止める
//! - ジョブのあるスレッドは、ジョブのシェルの見張りを開けた時だけエージェント本体を止め、シェルが
//!   終わったら起こし直して necoder の知らせを 1 通送る（上限 [`background_jobs::WATCH_LIMIT`] を
//!   過ぎたら「まだ終わっていない」と知らせる）
//! - シェルが見つからない・見張れない・止めるとシェルも消える OS（mac / Linux は未確認）では止めない

use super::*;
use background_jobs::JobWait;

impl AgentPanel {
    /// このパネルの猶予（分）。`0` = 止めない。Chat は何本も開いたままになりがちなので別の設定を持つ。
    fn idle_stop_minutes(&self, cx: &App) -> u64 {
        let settings = settings::get(cx);
        if self.chat_mode {
            settings.chat.idle_stop_minutes
        } else {
            settings.agent_idle_stop_minutes
        }
    }

    /// 猶予が明けた頃に見回る予約（セッションが立った時とターン終了ごとに 1 回）。
    pub(crate) fn schedule_idle_agent_sweep(&mut self, cx: &mut Context<Self>) {
        let minutes = self.idle_stop_minutes(cx);
        if minutes == 0 {
            return;
        }
        let delay = std::time::Duration::from_secs(minutes * 60 + 5);
        cx.spawn(async move |panel, cx| {
            cx.background_executor().timer(delay).await;
            let _ = panel.update(cx, |panel, cx| panel.stop_idle_agents(cx));
        })
        .detach();
    }

    /// 猶予を過ぎて静かなスレッドのエージェントを止める。止めた本数を返す。
    ///
    /// 止めないもの: 走行中・承認待ち・回答待ち・送信待ちの入力があるスレッド、会話を引き継げない
    /// スレッド（止めると文脈が失われる）、まだ猶予の内のスレッド。
    pub fn stop_idle_agents(&mut self, cx: &mut Context<Self>) -> usize {
        let minutes = self.idle_stop_minutes(cx);
        if minutes == 0 {
            return 0;
        }
        let cutoff = now_unix_ms() - (minutes as i64) * 60_000;
        self.stop_agents_quiet_since(cutoff, cx)
    }

    /// 静かで会話を引き継げるスレッドのエージェントを、猶予を待たずに今止める（リソースの画面の
    /// 「使っていないエージェントを止める」・O22）。止める条件は猶予以外 [`Self::stop_idle_agents`] と同じ。
    pub fn stop_quiet_agents(&mut self, cx: &mut Context<Self>) -> usize {
        self.stop_agents_quiet_since(i64::MAX, cx)
    }

    /// いま止められるエージェントの数（動いていて・静かで・会話を引き継げる）。ジョブを待っている
    /// スレッドは、見張れる見込みのある物だけ数える（実際に見張れるかは止める時に確かめる）。
    pub fn stoppable_agent_count(&self) -> usize {
        let watchable = self.job_watcher.shells_outlive_agent();
        self.threads
            .iter()
            .filter(|thread| thread.command_tx.is_some() && Self::can_stop_agent_of(thread))
            .filter(|thread| {
                thread.jobs.pending.is_empty() || (watchable && thread.jobs.agent_pid.is_some())
            })
            .count()
    }

    /// 止めてよいスレッドか: 走行中・承認待ち・回答待ちでなく、送信待ちの入力も応答待ちの差し込みも
    /// 無く、会話を引き継げる。
    fn can_stop_agent_of(thread: &Thread) -> bool {
        let quiet = matches!(
            thread.activity(),
            ThreadActivity::Idle | ThreadActivity::Done { .. }
        ) && thread.queued_prompts.is_empty()
            && thread.steering.is_none();
        let resumable = thread.session_resumable && thread.acp_session_id.is_some();
        quiet && resumable
    }

    /// Chat: 止めておいたエージェントを、入力欄に打ち始めた時点で起こし直す。
    ///
    /// 起こし直した Claude は、claude.ai のコネクタ（Gmail など）の一覧を起動の後で取りに行く。
    /// 送信で起こすと一覧が揃うまで最初の指示を待たせる（acp_client の `connector_grace`）ので、
    /// 打っている間に起こしておけば、その待ちが表に出ない。会話を引き継げるスレッドだけ
    /// （`session/load` で同じ会話に戻る）。1 回止めるごとに 1 回だけ試す（起こせなくても連打しない）。
    pub(crate) fn wake_agent_for_typing(&mut self, cx: &mut Context<Self>) {
        if !self.chat_mode {
            return;
        }
        let index = self.active;
        let Some(thread) = self.threads.get(index) else {
            return;
        };
        if thread.command_tx.is_some()
            || thread.running
            || !thread.session_resumable
            || thread.acp_session_id.is_none()
            || self.typing_woken.contains(&thread.id)
        {
            return;
        }
        if self.composer.read(cx).plain_text().trim().is_empty() {
            return;
        }
        self.typing_woken.insert(thread.id.clone());
        let Some(cwd) = self.session_cwd(index) else {
            return;
        };
        // 起こせなければ黙る（送れば同じ経路で理由が出る）。
        let Ok((command_tx, serial, usage_key)) = self.start_session(index, cwd, cx) else {
            return;
        };
        if let Some(thread) = self.threads.get_mut(index) {
            thread.command_tx = Some(command_tx);
            thread.session_serial = serial;
            thread.usage_key = Some(usage_key);
            thread.session_lost = false;
            thread.session_seated = thread.seat.is_some();
        }
        cx.notify();
    }

    /// `cutoff`（unix ms）より前から使っていない、止めてよいスレッドのエージェントを止める。
    ///
    /// ジョブを待っているスレッドは、見張りを開けた時だけ止める（開いてから止める＝止めた後に
    /// シェルを見失わない）。開けなければ止めない。
    fn stop_agents_quiet_since(&mut self, cutoff: i64, cx: &mut Context<Self>) -> usize {
        let watcher = self.job_watcher.clone();
        let mut stopped = Vec::new();
        let mut watched: Vec<(String, Vec<(String, JobWait)>)> = Vec::new();
        for (index, thread) in self.threads.iter_mut().enumerate() {
            if thread.command_tx.is_none()
                || !Self::can_stop_agent_of(thread)
                || thread.last_active_at_ms >= cutoff
            {
                continue;
            }
            if !thread.jobs.pending.is_empty() {
                let Some(waits) = Self::watch_jobs_of(thread, watcher.as_ref()) else {
                    continue; // 見張れない＝止めない（止めるとジョブの終わりの知らせが届かない）
                };
                let jobs = std::mem::take(&mut thread.jobs.pending);
                let ids = jobs.iter().map(|job| job.id.clone());
                watched.push((thread.id.clone(), ids.zip(waits).collect()));
                thread.jobs.watching.extend(jobs);
            }
            thread.command_tx = None;
            // 自分で止めたセッションの終了を「切れました」と報告させない（先張りの畳みと同じ作法）。
            thread.session_serial = 0;
            thread.jobs.process_ended();
            stopped.push(index);
            // 次に打ち始めたら、また起こし直してよい。
            self.typing_woken.remove(&thread.id);
        }
        if stopped.is_empty() {
            return 0;
        }
        for (thread_id, waits) in watched {
            for (job_id, wait) in waits {
                self.await_background_job(thread_id.clone(), job_id, wait, cx);
            }
        }
        for index in &stopped {
            self.tidy_chat_dir(*index);
        }
        self.sync_running_registry(cx);
        self.refresh_chat_rows(cx);
        cx.notify();
        stopped.len()
    }

    /// ジョブを待っているスレッドの、ジョブのシェルの見張りを開く。止めるとシェルも消える OS・
    /// エージェントの PID が分からない（remote）・シェルが見つからない／開けない時は `None`。
    fn watch_jobs_of(
        thread: &Thread,
        watcher: &dyn background_jobs::JobWatcher,
    ) -> Option<Vec<JobWait>> {
        if !watcher.shells_outlive_agent() {
            return None;
        }
        let pid = thread.jobs.agent_pid?;
        let waits = watcher.watch(pid, &thread.jobs.pending, background_jobs::WATCH_LIMIT)?;
        (waits.len() == thread.jobs.pending.len()).then_some(waits)
    }

    /// 止めたスレッドのジョブ 1 つの終わり（か上限）を待ち、来たら起こし直して知らせる。
    fn await_background_job(
        &mut self,
        thread_id: String,
        job_id: String,
        wait: JobWait,
        cx: &mut Context<Self>,
    ) {
        cx.spawn(async move |panel, cx| {
            let ended = wait.await;
            // パネルが閉じていれば、知らせる先も無い。
            panel
                .update(cx, |panel, cx| {
                    panel.on_background_job_settled(&thread_id, &job_id, ended, cx)
                })
                .ok();
        })
        .detach();
    }

    /// 見張っていたジョブが終わった（`ended`）か、上限を過ぎた。スレッドへ知らせを 1 通送る
    /// （エージェントは止めてあるので、送信が `session/load` で同じ会話に起こし直す）。
    pub(crate) fn on_background_job_settled(
        &mut self,
        thread_id: &str,
        job_id: &str,
        ended: bool,
        cx: &mut Context<Self>,
    ) {
        let Some(index) = self.thread_index_by_id(thread_id) else {
            return; // スレッドは閉じられた
        };
        let Some(thread) = self.threads.get_mut(index) else {
            return;
        };
        let Some(position) = thread.jobs.watching.iter().position(|job| job.id == job_id) else {
            return;
        };
        let job = thread.jobs.watching.remove(position);
        thread
            .jobs
            .notices
            .push(background_jobs::job_notice(&job, ended));
        self.flush_job_notices(index, cx);
    }

    /// 溜まったジョブの知らせを 1 通送る。スレッドが動いている間・送信待ちがある間は送らない
    /// （ターンが終わった時にまた呼ばれる）。
    pub(crate) fn flush_job_notices(&mut self, index: usize, cx: &mut Context<Self>) {
        let Some(thread) = self.threads.get_mut(index) else {
            return;
        };
        if thread.jobs.notices.is_empty()
            || thread.running
            || thread.auth_required
            || thread.steering.is_some()
            || !thread.queued_prompts.is_empty()
        {
            return;
        }
        let text = thread.jobs.notices.remove(0);
        self.send_auto_prompt_to(index, &i18n::t!("agent.background_job_source"), text, cx);
    }

    /// エージェントがジョブの知らせを受けて 1 ターン回し終えた。シェルがもう無いジョブの印を外し、
    /// 自発のターンも「使った」に数えて見回りを予約し直す（necoder が送ったターンではないので、
    /// ターン終了の予約が掛からない）。
    pub(crate) fn on_background_task_notified(&mut self, index: usize, cx: &mut Context<Self>) {
        let watcher = self.job_watcher.clone();
        let Some(thread) = self.threads.get_mut(index) else {
            return;
        };
        thread.last_active_at_ms = now_unix_ms();
        let running = thread
            .jobs
            .agent_pid
            .filter(|_| !thread.jobs.pending.is_empty())
            .and_then(|pid| watcher.running(pid, &thread.jobs.pending));
        match running {
            Some(running) => {
                let mut running = running.into_iter();
                thread
                    .jobs
                    .pending
                    .retain(|_| running.next().unwrap_or(true));
            }
            // シェルを数えられない（remote など）: 待っていたのが 1 つだけなら、それの知らせ。
            None if thread.jobs.pending.len() == 1 => thread.jobs.pending.clear(),
            None => {}
        }
        self.schedule_idle_agent_sweep(cx);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn settings_for_test(cx: &mut gpui::TestAppContext, label: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "necoder_agent_idle_{label}_{}_{}.json",
            std::process::id(),
            now_unix_ms()
        ));
        std::fs::write(
            &path,
            r#"{"onboarded":true,"agent_prewarm":false,"agent_idle_stop_minutes":15}"#,
        )
        .unwrap();
        cx.update(|cx| settings::init(Some(path.clone()), None, cx));
        path
    }

    /// 送信路だけ持つ（実エージェントを起こさない）、会話を引き継げるスレッドにする。
    fn live_thread(name: &str, last_active_at_ms: i64) -> Thread {
        let (command_tx, _commands) = mpsc::unbounded::<SessionCommand>();
        let mut thread = Thread::empty(name.to_string(), 0);
        thread.command_tx = Some(command_tx);
        thread.acp_session_id = Some(format!("session-{name}"));
        thread.session_resumable = true;
        thread.last_active_at_ms = last_active_at_ms;
        thread
    }

    #[gpui::test]
    fn only_quiet_resumable_threads_past_the_grace_are_stopped(cx: &mut gpui::TestAppContext) {
        let settings_path = settings_for_test(cx, "rules");
        let (panel, cx) = cx.add_window_view(|_window, cx| AgentPanel::new(Theme::dark(), cx));
        panel.update(cx, |panel, cx| {
            let long_ago = now_unix_ms() - 60 * 60_000;
            let mut running = live_thread("running", long_ago);
            running.running = true;
            let mut queued = live_thread("queued", long_ago);
            queued.queued_prompts.push("次にこれ".into());
            let mut cannot_resume = live_thread("no-load-session", long_ago);
            cannot_resume.session_resumable = false;
            let recent = live_thread("recent", now_unix_ms());
            let mut finished = live_thread("finished-unseen", long_ago);
            finished.done = Some(TurnEnd::Completed);
            panel.threads = vec![
                live_thread("quiet", long_ago),
                running,
                queued,
                cannot_resume,
                recent,
                finished,
            ];
            panel.active = 0;

            assert_eq!(panel.stop_idle_agents(cx), 2);
            let alive: Vec<&str> = panel
                .threads
                .iter()
                .filter(|thread| thread.command_tx.is_some())
                .map(|thread| thread.name.as_ref())
                .collect();
            assert_eq!(
                alive,
                vec!["running", "queued", "no-load-session", "recent"],
                "止まるのは、静かで・引き継げて・猶予を過ぎたスレッドだけ"
            );
            let quiet = &panel.threads[0];
            assert!(
                !quiet.session_lost,
                "自分で止めたものを「切れました」にしない"
            );
            assert_eq!(
                quiet.acp_session_id.as_deref(),
                Some("session-quiet"),
                "次の送信で同じ会話を引き継ぐための id は残す"
            );
        });
        let _ = std::fs::remove_file(settings_path);
    }

    /// リソースの画面から「今止める」: 猶予は待たないが、止めてよい条件は同じ（O22）。
    #[gpui::test]
    fn quiet_agents_can_be_stopped_now_without_waiting(cx: &mut gpui::TestAppContext) {
        let settings_path = settings_for_test(cx, "now");
        let (panel, cx) = cx.add_window_view(|_window, cx| AgentPanel::new(Theme::dark(), cx));
        panel.update(cx, |panel, cx| {
            let mut running = live_thread("running", now_unix_ms());
            running.running = true;
            let mut cannot_resume = live_thread("no-load-session", now_unix_ms());
            cannot_resume.session_resumable = false;
            panel.threads = vec![
                live_thread("just-used", now_unix_ms()),
                running,
                cannot_resume,
            ];
            panel.active = 0;
            assert_eq!(panel.stoppable_agent_count(), 1);
            assert_eq!(
                panel.stop_quiet_agents(cx),
                1,
                "使った直後でも静かなら止める"
            );
            assert_eq!(panel.stoppable_agent_count(), 0);
            assert!(panel.threads[1].command_tx.is_some(), "走行中は止めない");
            assert!(
                panel.threads[2].command_tx.is_some(),
                "引き継げない会話は止めない"
            );
        });
        std::fs::remove_file(settings_path).ok();
    }

    /// `/compact` は**いつでも**押せる: 弁が止めた後も（次の送信が `session/load` で引き継ぐ）、実行中も
    /// （キューに積んでターン完了後に送る・二重には積まない）、トークン数を報告しないエージェントでも。
    /// 押せないのは、送る先の会話が無い（id も送信路も無い＝一度も起こしていない）スレッドだけ。
    #[gpui::test]
    fn compact_is_always_available_once_a_conversation_exists(cx: &mut gpui::TestAppContext) {
        let settings_path = settings_for_test(cx, "compact");
        let (panel, cx) = cx.add_window_view(|_window, cx| AgentPanel::new(Theme::dark(), cx));
        panel.update(cx, |panel, cx| {
            let long_ago = now_unix_ms() - 60 * 60_000;
            let quiet = live_thread("quiet", long_ago);
            let mut running = live_thread("running", long_ago);
            running.running = true;
            let mut no_usage = live_thread("no-usage", long_ago);
            no_usage.tokens_used = 0;
            let never_started = Thread::empty("never-started".to_string(), 0);
            panel.threads = vec![quiet, running, no_usage, never_started];
            panel.active = 0;

            assert!(panel.threads[0].can_compact());
            assert_eq!(panel.stop_idle_agents(cx), 2);
            assert!(panel.threads[0].command_tx.is_none(), "弁が止めた");
            assert!(
                panel.threads[0].can_compact(),
                "止めても id が残る＝次の送信が引き継ぐので /compact は出したまま"
            );
            assert!(
                panel.threads[2].can_compact(),
                "使用量を報告しないエージェントでも出す"
            );
            assert!(
                !panel.threads[3].can_compact(),
                "送信路も id も無い（一度も起こしていない）スレッドには出さない"
            );

            // 実行中に押すとキューへ（composer の送信と同じ）。2 度押しても 1 つ。
            panel.active = 1;
            assert!(panel.threads[1].can_compact(), "実行中でも押せる");
            panel.compact_context(cx);
            panel.compact_context(cx);
            assert_eq!(
                panel.threads[1].queued_prompts,
                vec!["/compact".to_string()],
                "実行中の /compact はターン完了後に送るキューへ・二重には積まない"
            );
        });
        std::fs::remove_file(settings_path).ok();
    }

    /// 先張りのまま 1 度も送らないセッションにはターン終了が来ない。立った時の予約で回収する
    /// （2026-11-04・これが無くて 13 本が 1 時間以上残っていた）。
    #[gpui::test]
    fn a_session_that_never_ran_a_turn_is_still_swept(cx: &mut gpui::TestAppContext) {
        let settings_path = settings_for_test(cx, "never-used");
        let (panel, cx) = cx.add_window_view(|_window, cx| AgentPanel::new(Theme::dark(), cx));
        panel.update(cx, |panel, cx| {
            panel.threads = vec![live_thread("prewarmed", 0)];
            panel.active = 0;
            panel.on_event(
                0,
                AgentEvent::SessionStarted {
                    session_id: "session-prewarmed".into(),
                    resumed: false,
                    resumable: true,
                    steerable: false,
                },
                cx,
            );
            // 時計は仮想なので、壁時計で見る「最後に使った時刻」だけ猶予の外へ置く。
            panel.threads[0].last_active_at_ms = 0;
        });
        cx.executor()
            .advance_clock(std::time::Duration::from_secs(15 * 60 + 6));
        cx.run_until_parked();
        panel.update(cx, |panel, _cx| {
            assert!(
                panel.threads[0].command_tx.is_none(),
                "ターンが無くても猶予が明けたら止まる"
            );
        });
        std::fs::remove_file(settings_path).ok();
    }

    /// 先張りだけで畳まれた白紙のスレッドは、次のセッションで「引き継げなかった」と言わない。
    #[gpui::test]
    fn a_blank_thread_is_not_told_it_lost_a_conversation(cx: &mut gpui::TestAppContext) {
        let settings_path = settings_for_test(cx, "blank-note");
        let (panel, cx) = cx.add_window_view(|_window, cx| AgentPanel::new(Theme::dark(), cx));
        panel.update(cx, |panel, cx| {
            panel.threads = vec![live_thread("blank", 0)];
            panel.active = 0;
            panel.on_event(
                0,
                AgentEvent::SessionStarted {
                    session_id: "session-new".into(),
                    resumed: false,
                    resumable: true,
                    steerable: false,
                },
                cx,
            );
            assert!(panel.threads[0].session_note.is_none());
        });
        std::fs::remove_file(settings_path).ok();
    }

    #[gpui::test]
    fn zero_minutes_turns_the_valve_off(cx: &mut gpui::TestAppContext) {
        let path = std::env::temp_dir().join(format!(
            "necoder_agent_idle_off_{}_{}.json",
            std::process::id(),
            now_unix_ms()
        ));
        std::fs::write(&path, r#"{"onboarded":true,"agent_idle_stop_minutes":0}"#).unwrap();
        cx.update(|cx| settings::init(Some(path.clone()), None, cx));
        let (panel, cx) = cx.add_window_view(|_window, cx| AgentPanel::new(Theme::dark(), cx));
        panel.update(cx, |panel, cx| {
            panel.threads = vec![live_thread("quiet", 0)];
            panel.active = 0;
            assert_eq!(panel.stop_idle_agents(cx), 0);
            assert!(panel.threads[0].command_tx.is_some());
        });
        let _ = std::fs::remove_file(path);
    }

    // ── バックグラウンドのジョブを待っているスレッド（background_jobs） ──

    /// 試験用の見張り: 見張りを開いた記録を残し、ジョブの終わりは試験が送り口から決める。
    #[derive(Default)]
    struct FakeWatcher {
        /// 止めた後もシェルが生き残る OS のふり。
        outlive: bool,
        /// この PID のエージェントのシェルは見つからない（見張れない）。
        unwatchable: Vec<u32>,
        /// 開いた見張り（エージェントの PID とジョブ id）。
        watched: RefCell<Vec<(u32, Vec<String>)>>,
        /// ジョブ id ごとの終わりの送り口（`true` = 終わった・`false` = 上限を過ぎた）。
        finish: RefCell<HashMap<String, futures::channel::oneshot::Sender<bool>>>,
        /// 完了通知の時に返す「まだ動いているか」。
        running: RefCell<Option<Vec<bool>>>,
    }

    impl background_jobs::JobWatcher for FakeWatcher {
        fn shells_outlive_agent(&self) -> bool {
            self.outlive
        }

        fn watch(
            &self,
            agent_pid: u32,
            jobs: &[acp_client::background::BackgroundJob],
            limit: std::time::Duration,
        ) -> Option<Vec<background_jobs::JobWait>> {
            assert_eq!(limit, background_jobs::WATCH_LIMIT);
            if self.unwatchable.contains(&agent_pid) {
                return None;
            }
            self.watched
                .borrow_mut()
                .push((agent_pid, jobs.iter().map(|job| job.id.clone()).collect()));
            Some(
                jobs.iter()
                    .map(|job| {
                        let (sender, receiver) = futures::channel::oneshot::channel();
                        self.finish.borrow_mut().insert(job.id.clone(), sender);
                        futures::FutureExt::boxed(futures::FutureExt::map(receiver, |ended| {
                            ended.unwrap_or(true)
                        }))
                    })
                    .collect(),
            )
        }

        fn running(
            &self,
            _agent_pid: u32,
            _jobs: &[acp_client::background::BackgroundJob],
        ) -> Option<Vec<bool>> {
            self.running.borrow().clone()
        }
    }

    impl FakeWatcher {
        fn finish(&self, job_id: &str, ended: bool) {
            self.finish
                .borrow_mut()
                .remove(job_id)
                .expect("見張っているジョブ")
                .send(ended)
                .expect("待ちが生きている");
        }
    }

    fn job(id: &str, command: &str) -> acp_client::background::BackgroundJob {
        acp_client::background::BackgroundJob {
            id: id.to_string(),
            tool_call_id: format!("toolu_{id}"),
            command: Some(command.to_string()),
            output_path: Some(format!("C:\\Temp\\claude\\tasks\\{id}.output")),
        }
    }

    /// 猶予を過ぎて静かな、ジョブを待っているスレッド（エージェントの PID 付き）。
    fn waiting_thread(name: &str, pid: Option<u32>, jobs: &[&str]) -> Thread {
        let mut thread = live_thread(name, 0);
        thread.jobs.agent_pid = pid;
        thread.jobs.pending = jobs.iter().map(|id| job(id, "sleep 120")).collect();
        thread
    }

    fn alive_names(panel: &AgentPanel) -> Vec<String> {
        panel
            .threads
            .iter()
            .filter(|thread| thread.command_tx.is_some())
            .map(|thread| thread.name.to_string())
            .collect()
    }

    fn auto_prompts(thread: &Thread) -> Vec<(String, String)> {
        thread
            .entries
            .iter()
            .filter_map(|entry| match entry {
                Entry::AutoPrompt(auto) => Some((auto.source.to_string(), auto.text.to_string())),
                _ => None,
            })
            .collect()
    }

    /// ジョブ無しなら止める／見張れるならエージェント本体だけ止めて見張りを登録する／PID が無い・
    /// 見張れないなら止めない。
    #[gpui::test]
    fn threads_waiting_for_jobs_are_stopped_only_once_the_shells_are_watched(
        cx: &mut gpui::TestAppContext,
    ) {
        let settings_path = settings_for_test(cx, "jobs-watch");
        let (panel, cx) = cx.add_window_view(|_window, cx| AgentPanel::new(Theme::dark(), cx));
        let watcher = Rc::new(FakeWatcher {
            outlive: true,
            unwatchable: vec![300],
            ..FakeWatcher::default()
        });
        panel.update(cx, |panel, cx| {
            panel.job_watcher = watcher.clone();
            panel.threads = vec![
                live_thread("no-jobs", 0),
                waiting_thread("watched", Some(100), &["b1", "b2"]),
                waiting_thread("no-pid", None, &["b3"]),
                waiting_thread("unwatchable", Some(300), &["b4"]),
            ];
            panel.active = 0;

            assert_eq!(
                panel.stoppable_agent_count(),
                3,
                "PID の無いスレッドは数えない"
            );
            assert_eq!(panel.stop_idle_agents(cx), 2);
            assert_eq!(
                alive_names(panel),
                vec!["no-pid", "unwatchable"],
                "ジョブ無しと、見張れたスレッドだけ止まる"
            );
            assert_eq!(
                *watcher.watched.borrow(),
                vec![(100, vec!["b1".to_string(), "b2".to_string()])],
                "止める前に、エージェントの PID からジョブごとの見張りを開いた"
            );
            let watched = &panel.threads[1];
            assert_eq!(
                watched
                    .jobs
                    .watching
                    .iter()
                    .map(|job| job.id.as_str())
                    .collect::<Vec<_>>(),
                vec!["b1", "b2"]
            );
            assert!(watched.jobs.pending.is_empty());
            assert_eq!(
                watched.jobs.agent_pid, None,
                "止めたプロセスの PID は忘れる"
            );
            assert_eq!(
                watched.acp_session_id.as_deref(),
                Some("session-watched"),
                "起こし直す時に同じ会話を引き継ぐ id は残す"
            );
            assert_eq!(
                panel.threads[3].jobs.pending.len(),
                1,
                "見張れなければ印もそのまま"
            );
        });
        std::fs::remove_file(settings_path).ok();
    }

    /// 止めるとジョブのシェルも消える OS（mac / Linux は未確認）では、ジョブを待つスレッドは止めない。
    #[gpui::test]
    fn threads_waiting_for_jobs_stay_up_where_the_shells_die_with_the_agent(
        cx: &mut gpui::TestAppContext,
    ) {
        let settings_path = settings_for_test(cx, "jobs-die");
        let (panel, cx) = cx.add_window_view(|_window, cx| AgentPanel::new(Theme::dark(), cx));
        let watcher = Rc::new(FakeWatcher::default());
        panel.update(cx, |panel, cx| {
            panel.job_watcher = watcher.clone();
            panel.threads = vec![
                live_thread("no-jobs", 0),
                waiting_thread("waiting", Some(100), &["b1"]),
            ];
            panel.active = 0;
            assert_eq!(panel.stop_idle_agents(cx), 1);
            assert_eq!(alive_names(panel), vec!["waiting"]);
            assert!(watcher.watched.borrow().is_empty(), "見張りも開かない");
        });
        std::fs::remove_file(settings_path).ok();
    }

    /// ジョブが終わったら起こし直して自動で 1 通送る／上限を過ぎたら「まだ終わっていない」と知らせる。
    #[gpui::test]
    fn a_settled_job_sends_one_notice_to_its_stopped_thread(cx: &mut gpui::TestAppContext) {
        let settings_path = settings_for_test(cx, "jobs-wake");
        let (panel, cx) = cx.add_window_view(|_window, cx| AgentPanel::new(Theme::dark(), cx));
        let watcher = Rc::new(FakeWatcher {
            outlive: true,
            ..FakeWatcher::default()
        });
        panel.update(cx, |panel, cx| {
            panel.job_watcher = watcher.clone();
            panel.threads = vec![waiting_thread("watched", Some(100), &["b1", "b2"])];
            panel.active = 0;
            assert_eq!(panel.stop_idle_agents(cx), 1);
        });

        watcher.finish("b1", true);
        cx.run_until_parked();
        panel.update(cx, |panel, _cx| {
            let thread = &panel.threads[0];
            let sent = auto_prompts(thread);
            assert_eq!(sent.len(), 1, "終わったジョブ 1 つにつき 1 通: {sent:?}");
            let (source, text) = &sent[0];
            assert_eq!(source, &i18n::t!("agent.background_job_source"));
            assert_eq!(
                text,
                &i18n::t!(
                    "agent.background_job_done",
                    "id" => "b1",
                    "command" => "sleep 120",
                    "output" => "C:\\Temp\\claude\\tasks\\b1.output"
                )
            );
            assert_eq!(
                thread
                    .jobs
                    .watching
                    .iter()
                    .map(|job| job.id.as_str())
                    .collect::<Vec<_>>(),
                vec!["b2"],
                "知らせたジョブは見張りから外す"
            );
            assert_eq!(
                thread.acp_session_id.as_deref(),
                Some("session-watched"),
                "送信は同じ会話へ（session/load で起こし直す）"
            );
        });

        // 上限を過ぎた: 起こして「まだ終わっていない」と知らせる。
        watcher.finish("b2", false);
        cx.run_until_parked();
        panel.update(cx, |panel, _cx| {
            let thread = &panel.threads[0];
            let sent = auto_prompts(thread);
            assert_eq!(sent.len(), 2, "{sent:?}");
            assert_eq!(
                sent[1].1,
                i18n::t!(
                    "agent.background_job_still_running",
                    "id" => "b2",
                    "command" => "sleep 120",
                    "output" => "C:\\Temp\\claude\\tasks\\b2.output",
                    "hours" => 2
                )
            );
            assert!(thread.jobs.watching.is_empty());
        });
        std::fs::remove_file(settings_path).ok();
    }

    /// 起こし直した後でスレッドが動いていたら、知らせは溜めてターンが終わってから送る（割り込まない）。
    #[gpui::test]
    fn a_notice_for_a_busy_thread_waits_for_the_turn_to_end(cx: &mut gpui::TestAppContext) {
        let settings_path = settings_for_test(cx, "jobs-busy");
        let (panel, cx) = cx.add_window_view(|_window, cx| AgentPanel::new(Theme::dark(), cx));
        let watcher = Rc::new(FakeWatcher {
            outlive: true,
            ..FakeWatcher::default()
        });
        let (command_tx, mut commands) = mpsc::unbounded::<SessionCommand>();
        panel.update(cx, |panel, cx| {
            panel.job_watcher = watcher.clone();
            panel.threads = vec![waiting_thread("watched", Some(100), &["b1"])];
            panel.active = 0;
            assert_eq!(panel.stop_idle_agents(cx), 1);
            // 人が先に送って、エージェントが起きて動いている。
            panel.dest_cwd = Some(std::env::temp_dir());
            let thread = &mut panel.threads[0];
            thread.command_tx = Some(command_tx);
            thread.running = true;
        });
        watcher.finish("b1", true);
        cx.run_until_parked();
        panel.update(cx, |panel, cx| {
            assert!(
                auto_prompts(&panel.threads[0]).is_empty(),
                "動いている間は送らない"
            );
            assert_eq!(panel.threads[0].jobs.notices.len(), 1);
            panel.on_event(
                0,
                AgentEvent::TurnEnded {
                    reason: TurnEnd::Completed,
                },
                cx,
            );
            assert_eq!(
                auto_prompts(&panel.threads[0]).len(),
                1,
                "ターンが終わったら送る"
            );
            assert!(panel.threads[0].jobs.notices.is_empty());
        });
        let sent = std::iter::from_fn(|| commands.try_recv().ok())
            .filter_map(|command| match command {
                SessionCommand::Prompt(text) => Some(text),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert!(
            sent.iter()
                .any(|text| text.contains("b1") && text.contains("necoder-event")),
            "起きているエージェントへ知らせとして届く: {sent:?}"
        );
        std::fs::remove_file(settings_path).ok();
    }

    /// ツール呼び出しからジョブを控え、完了通知が届いたらシェルの残っていないジョブの印を外す。
    /// 新しいプロセスが立ったら前のプロセスのジョブは忘れる。
    #[gpui::test]
    fn jobs_are_noted_from_tool_calls_and_cleared_by_their_notification(
        cx: &mut gpui::TestAppContext,
    ) {
        let settings_path = settings_for_test(cx, "jobs-note");
        let (panel, cx) = cx.add_window_view(|_window, cx| AgentPanel::new(Theme::dark(), cx));
        let watcher = Rc::new(FakeWatcher {
            outlive: true,
            ..FakeWatcher::default()
        });
        let tool = |id: &str, shell: Option<(&str, bool)>, output: Option<String>| {
            acp_client::ToolCallInfo {
                id: id.to_string(),
                title: Some("Bash".into()),
                kind: Some(acp_client::ToolCallKind::Execute),
                locations: Vec::new(),
                diffs: Vec::new(),
                completed: output.as_ref().map(|_| true),
                output,
                parent: None,
                shell: shell.map(|(command, run_in_background)| {
                    acp_client::background::ShellInput {
                        command: command.to_string(),
                        run_in_background,
                    }
                }),
            }
        };
        let started = |id: &str| {
            format!(
                "```console\nCommand running in background with ID: {id}. Output is being written to: /tmp/claude/tasks/{id}.output. You will be notified when it completes.\n```"
            )
        };
        panel.update(cx, |panel, cx| {
            panel.job_watcher = watcher.clone();
            panel.threads = vec![live_thread("live", now_unix_ms())];
            panel.active = 0;
            panel.on_event(0, AgentEvent::AgentProcess { pid: 4242 }, cx);
            for id in ["b1", "b2"] {
                panel.on_event(
                    0,
                    AgentEvent::ToolStarted(tool(id, Some(("sleep 120", true)), None)),
                    cx,
                );
                panel.on_event(
                    0,
                    AgentEvent::ToolUpdated(tool(id, None, Some(started(id)))),
                    cx,
                );
            }
            // 前で走ったコマンドは、同じ形の文を出してもジョブにしない。
            panel.on_event(
                0,
                AgentEvent::ToolStarted(tool("fg", Some(("cat notes", false)), None)),
                cx,
            );
            panel.on_event(
                0,
                AgentEvent::ToolUpdated(tool("fg", None, Some(started("fake")))),
                cx,
            );

            let thread = &panel.threads[0];
            assert_eq!(thread.jobs.agent_pid, Some(4242));
            assert_eq!(
                thread.jobs.pending,
                vec![
                    acp_client::background::BackgroundJob {
                        id: "b1".into(),
                        tool_call_id: "b1".into(),
                        command: Some("sleep 120".into()),
                        output_path: Some("/tmp/claude/tasks/b1.output".into()),
                    },
                    acp_client::background::BackgroundJob {
                        id: "b2".into(),
                        tool_call_id: "b2".into(),
                        command: Some("sleep 120".into()),
                        output_path: Some("/tmp/claude/tasks/b2.output".into()),
                    },
                ]
            );

            // b1 が終わってエージェントが自分で 1 ターン回した（b2 のシェルはまだ動いている）。
            *watcher.running.borrow_mut() = Some(vec![false, true]);
            panel.threads[0].last_active_at_ms = 0;
            panel.on_event(0, AgentEvent::BackgroundTaskNotified, cx);
            let thread = &panel.threads[0];
            assert_eq!(
                thread
                    .jobs
                    .pending
                    .iter()
                    .map(|job| job.id.as_str())
                    .collect::<Vec<_>>(),
                vec!["b2"],
                "知らせの届いたジョブの印が外れる"
            );
            assert!(
                thread.last_active_at_ms > 0,
                "自発のターンも使ったうちに数える（猶予を数え直す）"
            );

            *watcher.running.borrow_mut() = Some(vec![false]);
            panel.on_event(0, AgentEvent::BackgroundTaskNotified, cx);
            assert!(panel.threads[0].jobs.pending.is_empty());

            // 印が外れたスレッドは、普通に止まる。
            panel.threads[0].last_active_at_ms = 0;
            assert_eq!(panel.stop_idle_agents(cx), 1);
            assert!(
                watcher.watched.borrow().is_empty(),
                "ジョブが無ければ見張らない"
            );

            // 新しいプロセス: 前のプロセスのジョブはもう誰も待っていない。
            panel.threads[0].jobs.pending.push(job("old", "sleep 1"));
            panel.on_event(0, AgentEvent::AgentProcess { pid: 5151 }, cx);
            assert!(panel.threads[0].jobs.pending.is_empty());
            assert_eq!(panel.threads[0].jobs.agent_pid, Some(5151));
        });
        std::fs::remove_file(settings_path).ok();
    }
}
