//! Task の担当のスレッドと AI Review の往復（FLEET-V2 §4.6）。
//!
//! - **担当**: Task を作った時に necoder が起こしたスレッド（＋ Task・分解案の承認・CLI の作成）。その永続 id を
//!   DB の `task_owner_threads` に Task ごとに 1 本持ち、AI Review の結果の渡し先・`fleet_send` の宛先・Task 行の
//!   「頼んだこと」はそれを使う。選択中のタブでは決めない（Captain の `fleet_spawn_agent` が起こしたスレッドを
//!   担当と取り違えた R-039 の直し）。記録の無い古い Task は、最初の 1 回だけ前の選び方で決めて記録する
//! - **往復**: その Task で AI Review を押してから統合・アーカイブまで（DB の `ai_review_loops`）。その間は
//!   Captain の `fleet_send` / `fleet_spawn_agent` を断り、review_ready と `ai_review` では Captain を起こさない
use crate::workspace::*;

/// 記録した担当の読み出しの結果。
enum OwnerRecord {
    Recorded(String),
    /// 記録の無い Task（§4.6 の前に作った Task・CLI だけで作った Task）。
    Missing,
    /// DB を読めなかった。記録が無いとは限らないので、担当を決めも書きもしない（本来の担当を上書きしない）。
    Unknown,
}

/// 台帳の種類: AI Review を始めた（payload = `reviewer`）。Captain は起こさない（次の wake に同乗する）。
pub(crate) const AI_REVIEW_STARTED_EVENT: &str = "ai_review_started";

impl Workspace {
    /// 記録された担当の永続 id（最初に要る時に DB から読む）。読めなかった時は覚えない（次にまた読む）。
    fn recorded_task_owner(&mut self, space: &SpaceId) -> OwnerRecord {
        if let Some(known) = self.chrome.task_owner_threads.get(space) {
            return match known {
                Some(thread_id) => OwnerRecord::Recorded(thread_id.clone()),
                None => OwnerRecord::Missing,
            };
        }
        let loaded = match self.persistence.storage.as_ref() {
            None => Ok(None),
            #[cfg(test)]
            Some(_) if self.chrome.fail_task_owner_reads => {
                Err(anyhow::anyhow!("試験: 担当の読み出しを失敗させる"))
            }
            Some(storage) => storage.load_task_owner_thread(space.as_str()),
        };
        match loaded {
            Ok(loaded) => {
                self.chrome
                    .task_owner_threads
                    .insert(space.clone(), loaded.clone());
                loaded.map_or(OwnerRecord::Missing, OwnerRecord::Recorded)
            }
            Err(error) => {
                eprintln!("Task の担当のスレッドを読めない: {error:#}");
                OwnerRecord::Unknown
            }
        }
    }

    /// 読み込み済みの担当の永続 id（描画用・DB は読まない）。
    pub(crate) fn known_task_owner(&self, space: &SpaceId) -> Option<&str> {
        self.chrome
            .task_owner_threads
            .get(space)
            .and_then(|known| known.as_deref())
    }

    /// Task の担当を記録する（DB にもその場で書く — 直後の AI Review や `fleet_send` が読む）。
    pub(crate) fn record_task_owner(&mut self, space: &SpaceId, thread_id: &str) {
        self.chrome
            .task_owner_threads
            .insert(space.clone(), Some(thread_id.to_string()));
        if let Some(storage) = self.persistence.storage.as_ref() {
            if let Err(error) = storage.set_task_owner_thread(space.as_str(), Some(thread_id)) {
                eprintln!("Task の担当のスレッドを保存できない: {error:#}");
            }
        }
    }

    /// Task の担当のスレッド（パネル, 添字）。記録があればその id のスレッド（閉じられていれば `None`）。記録の無い
    /// 古い Task は前の選び方（[`Self::legacy_task_owner`]）で決めて、その場で記録する。DB を読めなかった時は
    /// `None`（選択中のタブを担当にしない・記録も書かない）。
    pub(crate) fn task_owner_thread(
        &mut self,
        index: usize,
        cx: &App,
    ) -> Option<(Entity<AgentPanel>, usize)> {
        let space = self
            .project_sessions
            .projects
            .get(index)?
            .task_space
            .id
            .clone();
        match self.recorded_task_owner(&space) {
            OwnerRecord::Recorded(thread_id) => self.thread_in_task(index, &thread_id, cx),
            OwnerRecord::Unknown => None,
            OwnerRecord::Missing => {
                let (panel, thread) = self.legacy_task_owner(index, cx)?;
                if let Some(thread_id) = panel.read(cx).thread_id(thread) {
                    self.record_task_owner(&space, &thread_id);
                }
                Some((panel, thread))
            }
        }
    }

    /// その Task のパネルのどれかにある、永続 id のスレッド。
    fn thread_in_task(
        &self,
        index: usize,
        thread_id: &str,
        cx: &App,
    ) -> Option<(Entity<AgentPanel>, usize)> {
        let session = self.project_sessions.sessions.get(index)?;
        std::iter::once(&session.agent_panel)
            .chain(session.fleet_agents.iter())
            .find_map(|panel| {
                let thread = panel.read(cx).thread_position(thread_id)?;
                Some((panel.clone(), thread))
            })
    }

    /// 記録の無い古い Task の担当の選び方（§4.6 の前の版）: 表示中のパネルの選択中のスレッドが席に座っていない・
    /// レビュー担当でなければそれ、違えば最初の普通のスレッド。
    fn legacy_task_owner(&self, index: usize, cx: &App) -> Option<(Entity<AgentPanel>, usize)> {
        let session = self.project_sessions.sessions.get(index)?;
        let mut panels = vec![session.agent_panel.clone()];
        panels.extend(session.fleet_agents.iter().cloned());
        panels.into_iter().find_map(|panel| {
            let read = panel.read(cx);
            let is_owner = |thread: usize| super::ai_review::is_owner_thread(read, thread);
            let active = read.active_thread();
            let thread = if is_owner(active) {
                Some(active)
            } else {
                (0..read.thread_count()).find(|thread| is_owner(*thread))
            }?;
            Some((panel.clone(), thread))
        })
    }

    /// Task の担当を起こす（Task を作った時・担当が無い時の AI Review の結果）: [`Self::ipc_spawn_into`] で起こして
    /// 選択中にし、その永続 id を担当として記録する。
    pub(crate) fn spawn_task_owner(
        &mut self,
        index: usize,
        agent: Option<String>,
        prompt: Option<String>,
        cx: &mut Context<Self>,
    ) -> serde_json::Value {
        let spawned = self.ipc_spawn_into(index, agent, prompt, true, cx);
        let thread_id = spawned
            .get("thread_index")
            .and_then(serde_json::Value::as_u64)
            .and_then(|thread| usize::try_from(thread).ok())
            .and_then(|thread| {
                self.project_sessions.sessions[index].fleet_agents[0]
                    .read(cx)
                    .thread_id(thread)
            });
        if let Some(thread_id) = thread_id {
            let space = self.project_sessions.projects[index].task_space.id.clone();
            self.record_task_owner(&space, &thread_id);
        }
        spawned
    }

    /// 同じフォルダに新しい Task を作った（id は worktree の場所から決まる）: 前の Task の担当と往復を引き継がない。
    pub(crate) fn forget_task_owner_and_review_loop(&mut self, space: &SpaceId) {
        self.chrome.task_owner_threads.insert(space.clone(), None);
        self.chrome.ai_review_loops.insert(space.clone(), false);
        if let Some(storage) = self.persistence.storage.as_ref() {
            if let Err(error) = storage
                .set_task_owner_thread(space.as_str(), None)
                .and_then(|()| storage.end_ai_review_loop(space.as_str()))
            {
                eprintln!("前の Task の担当と AI Review の往復を消せない: {error:#}");
            }
        }
    }

    /// Task が AI Review の往復中か（1 回目の AI Review を押してから統合・アーカイブまで・最初に要る時に DB から読む）。
    pub(crate) fn ai_review_loop_active(&mut self, space: &SpaceId) -> bool {
        // 開いている Task は今の phase が正（統合・アーカイブの遷移は DB へ背景で書く）。
        let finished = self
            .project_sessions
            .projects
            .iter()
            .find(|slot| slot.task_space.id == *space)
            .is_some_and(|slot| {
                matches!(
                    slot.task_space.phase,
                    TaskPhase::Integrated | TaskPhase::Archived
                )
            });
        if finished {
            return false;
        }
        if let Some(active) = self.chrome.ai_review_loops.get(space) {
            return *active;
        }
        let loaded = self.persistence.storage.as_ref().is_some_and(|storage| {
            storage
                .ai_review_loop_active(space.as_str())
                .unwrap_or_else(|error| {
                    eprintln!("AI Review の往復を読めない: {error:#}");
                    false
                })
        });
        self.chrome.ai_review_loops.insert(space.clone(), loaded);
        loaded
    }

    /// AI Review を押した: その Task の往復を始める（DB にもその場で書く — 直後の Captain の道具を断るため）。
    pub(crate) fn start_ai_review_loop(&mut self, space: &SpaceId) {
        self.chrome.ai_review_loops.insert(space.clone(), true);
        if let Some(storage) = self.persistence.storage.as_ref() {
            if let Err(error) = storage.start_ai_review_loop(space.as_str()) {
                eprintln!("AI Review の往復を保存できない: {error:#}");
            }
        }
    }

    /// 統合・アーカイブの遷移（`transition_task_space`）: 往復を終える。DB は同じ遷移の書き込みが消す。
    pub(crate) fn end_ai_review_loop(&mut self, space: &SpaceId) {
        self.chrome.ai_review_loops.insert(space.clone(), false);
    }

    /// 台帳に `ai_review_started` を 1 行残す（Captain は起こさない・次の wake と `fleet events` で読める）。
    pub(crate) fn record_ai_review_started(
        &mut self,
        space: &SpaceId,
        reviewer: &str,
        cx: &mut Context<Self>,
    ) {
        let Some(storage) = self.persistence.storage.clone() else {
            return;
        };
        let id = space.as_str().to_string();
        let payload = serde_json::json!({ "reviewer": reviewer }).to_string();
        cx.background_executor()
            .spawn(async move {
                if let Err(error) =
                    storage.append_task_event(&id, AI_REVIEW_STARTED_EVENT, &payload)
                {
                    eprintln!("AI Review の開始を台帳に書けない: {error:#}");
                }
            })
            .detach();
    }

    /// Captain の `fleet_send` / `fleet_spawn_agent` を断る理由（AI Review の往復中の Task）。通すなら `None`。
    pub(crate) fn captain_tool_refusal(&mut self, task_id: &str) -> Option<String> {
        self.ai_review_loop_active(&SpaceId(task_id.to_string()))
            .then(|| i18n::t!("ipc.err_ai_review_loop", "id" => task_id))
    }

    /// Captain の `fleet_spawn_agent` を断る理由（§4.6）: AI Review の往復中か、Task がレビュー待ち・統合待ち
    /// （review_ready / merge_ready）。レビューは人間が AI Review で回すので、その段の Task に担当を足させない
    /// （R-039 の 1 本目は、AI Review を押す前の review_ready で Captain が起こしたレビュー用のスレッドだった）。
    /// working・changes_requested（競合の解消など）・blocked などへは通す。`phase` は開いていれば今の phase、
    /// 開いていなければ台帳の phase。
    pub(crate) fn captain_spawn_refusal(
        &mut self,
        task_id: &str,
        phase: TaskPhase,
    ) -> Option<String> {
        self.captain_tool_refusal(task_id).or_else(|| {
            matches!(phase, TaskPhase::ReviewReady | TaskPhase::MergeReady).then(|| {
                i18n::t!("ipc.err_review_ready_spawn", "id" => task_id, "phase" => phase.as_str())
            })
        })
    }

    /// 台帳の 1 件が Captain を**起こさない**物か（台帳と次の wake の同乗には残る・§4.6）: AI Review の開始は
    /// いつも。往復中の Task の review_ready と `ai_review` も。
    pub(crate) fn is_quiet_for_captain(&mut self, event: &storage::TaskEventRecord) -> bool {
        match event.kind.as_str() {
            AI_REVIEW_STARTED_EVENT => true,
            super::ai_review::AI_REVIEW_EVENT => {
                self.ai_review_loop_active(&SpaceId(event.task_id.clone()))
            }
            "phase_changed" => {
                let payload: serde_json::Value =
                    serde_json::from_str(&event.payload).unwrap_or_default();
                payload.get("phase").and_then(serde_json::Value::as_str)
                    == Some(TaskPhase::ReviewReady.as_str())
                    && payload.get("reason").and_then(serde_json::Value::as_str)
                        != Some("task_created")
                    && self.ai_review_loop_active(&SpaceId(event.task_id.clone()))
            }
            _ => false,
        }
    }
}
