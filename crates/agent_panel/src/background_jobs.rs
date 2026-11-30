//! background_jobs — **バックグラウンドのジョブを待っているスレッド**の見分けと、止めた後の見張り。
//!
//! Claude Code の `run_in_background` / `Monitor` のジョブは、ターンが終わっても走り続ける。終わると
//! エージェントへ知らせ（`<task-notification>`）が届き、エージェントが自分で結果を確かめて続ける。
//! 使っていないエージェントを止める弁（[`super::idle`]）がこのエージェントを止めると、知らせの
//! 受け手がいなくなる（2026-11-30: 12:14 にターン終了 → 止まる → 12:38 に開き直すまで誰も気付かない）。
//!
//! だからジョブを待っているスレッドは、止める前にジョブのシェル（エージェントの子孫）の見張りを
//! 開いてから**エージェント本体だけ**を止め、シェルが終わったら `session/load` で起こし直して
//! necoder の知らせを 1 通送る。見張れない時は止めない（[`JobWatcher`]）。
//!
//! ジョブのシェルの見分け方: Claude Code がツールのために起こすシェルは、コマンドラインに
//! `shell-snapshots`（bash / zsh）か `CLAUDE_CODE_SHELL_LAUNCHER_SCRIPT`（Windows の PowerShell）を
//! 持つ（2026-11-30 に Windows で確かめた形）。ターンの外で生きているそのシェルがジョブ。どのジョブの
//! シェルかはコマンドの本文で照らし合わせ（PowerShell は本文を環境変数で渡すので載らない）、照らせない
//! 分は「残りが 1 対 1」の時だけ結ぶ。曖昧なら結ばない＝止めない。

use acp_client::background::{self, BackgroundJob, ShellInput};
use futures::future::BoxFuture;
use futures::FutureExt as _;
use std::collections::HashMap;
use std::time::Duration;

/// 見張りの上限。過ぎたら起こして「まだ終わっていない」と知らせる（エージェントが様子を見る）。
pub(crate) const WATCH_LIMIT: Duration = Duration::from_secs(2 * 60 * 60);

/// Claude Code のツールのシェルが持つ目印（コマンドラインの中）。
const TOOL_SHELL_MARKERS: [&str; 2] = ["shell-snapshots", "CLAUDE_CODE_SHELL_LAUNCHER_SCRIPT"];

/// スレッドが控えるジョブの状態。
#[derive(Default)]
pub(crate) struct ThreadJobs {
    /// 今のエージェントのプロセスの PID（手元で起こした時だけ）。
    pub(crate) agent_pid: Option<u32>,
    /// 結果を待っているシェルの道具の実引数（ツール呼び出しの相関 ID ごと・結果が届いたら外す）。
    shells: HashMap<String, ShellInput>,
    /// 今のエージェントが終わりを待っているジョブ（知らせが届いて、シェルが残っていなければ外す）。
    pub(crate) pending: Vec<BackgroundJob>,
    /// エージェントを止めて、necoder が終わりを見張っているジョブ。
    pub(crate) watching: Vec<BackgroundJob>,
    /// スレッドが動いている間に終わったジョブの知らせ（ターンが終わったら 1 通ずつ送る）。
    pub(crate) notices: Vec<String>,
}

impl ThreadJobs {
    /// エージェントのプロセスが立った。前のプロセスのジョブはもう誰も待っていない（その知らせは
    /// 新しいプロセスには届かない）ので忘れる。止めて見張っているジョブ（`watching`）は残す。
    pub(crate) fn new_process(&mut self, pid: u32) {
        self.agent_pid = Some(pid);
        self.shells.clear();
        self.pending.clear();
    }

    /// エージェントのプロセスが終わった（止めた・落ちた）。
    pub(crate) fn process_ended(&mut self) {
        self.agent_pid = None;
        self.shells.clear();
    }

    /// ツール呼び出しの開始・更新を見て、バックグラウンドのジョブを控える。
    pub(crate) fn observe_tool(&mut self, info: &acp_client::ToolCallInfo) {
        if let Some(shell) = &info.shell {
            self.shells.insert(info.id.clone(), shell.clone());
        }
        if let Some(output) = &info.output {
            let shell = self.shells.get(&info.id);
            if let Some(job) = background::background_job(&info.id, shell, output) {
                if !self.pending.iter().any(|known| known.id == job.id) {
                    self.pending.push(job);
                }
            }
        }
        if info.completed.is_some() {
            self.shells.remove(&info.id);
        }
    }
}

/// ジョブ 1 つの見張りの待ち。終わったら `true`、上限（[`WATCH_LIMIT`]）を過ぎたら `false`。
pub(crate) type JobWait = BoxFuture<'static, bool>;

/// ジョブのシェルを探して見張る口（試験では差し替える）。
pub(crate) trait JobWatcher {
    /// エージェントを止めた後もジョブのシェルが生き残る OS か。生き残らない OS では、ジョブを待って
    /// いるスレッドを止めない（止めるとジョブごと消え、知らせも届かない）。
    fn shells_outlive_agent(&self) -> bool;

    /// ジョブごとにシェルを探し、見張りを開く（`jobs` と同じ並び）。1 つでも見つからない・開けない
    /// ジョブがあれば `None`（＝止めない）。開いた時点で見張りは始まっている。
    fn watch(
        &self,
        agent_pid: u32,
        jobs: &[BackgroundJob],
        limit: Duration,
    ) -> Option<Vec<JobWait>>;

    /// ジョブごとに、シェルがまだ動いているか（`jobs` と同じ並び）。読めなければ `None`。
    fn running(&self, agent_pid: u32, jobs: &[BackgroundJob]) -> Option<Vec<bool>>;
}

/// 手元の OS で探して見張る（[`process_watch`]）。
pub(crate) struct SystemJobWatcher;

impl JobWatcher for SystemJobWatcher {
    /// Windows では、エージェントを止めた後もジョブのシェルが残ることを確かめてある（2026-11-30）。
    /// mac / Linux は未確認（Claude Code が終わり際にジョブを片付けるなら、止めるとジョブも消える）
    /// ので、確かめるまでは止めない側に倒す。
    fn shells_outlive_agent(&self) -> bool {
        cfg!(windows)
    }

    fn watch(
        &self,
        agent_pid: u32,
        jobs: &[BackgroundJob],
        limit: Duration,
    ) -> Option<Vec<JobWait>> {
        let shells = tool_shells(&process_watch::descendants(agent_pid).ok()?);
        let pairs = pair_jobs_with_shells(jobs, &shells);
        // 先に全部開く（1 つでも開けなければ、1 つも見張らない＝止めない）。
        let mut watches = Vec::new();
        for pid in pairs {
            let pid = pid?;
            let shell = shells.iter().find(|shell| shell.pid == pid)?;
            let watch = process_watch::ProcessWatch::open(pid).ok()?;
            // 一覧を読んでから開くまでに PID が再利用されていないか。
            if watch.command_line().as_deref() != Some(shell.command_line.as_str()) {
                return None;
            }
            watches.push(watch);
        }
        let mut waits = Vec::new();
        for watch in watches {
            let (sender, receiver) = futures::channel::oneshot::channel();
            std::thread::Builder::new()
                .name("necoder-job-watch".into())
                .spawn(move || {
                    // 待てなくなったら（OS のエラー）終わった扱いで起こす（エージェントが出力を確かめる）。
                    let ended = watch.wait(limit).unwrap_or_else(|error| {
                        eprintln!("ジョブのシェルを待てない: {error}");
                        true
                    });
                    // 受け手（パネル）が先に居なくなっていれば、知らせる先も無い。
                    sender.send(ended).ok();
                })
                .ok()?;
            // 見張りのスレッドが先に消えたら（起こり得ないが）終わった扱い。
            waits.push(receiver.map(|ended| ended.unwrap_or(true)).boxed());
        }
        Some(waits)
    }

    fn running(&self, agent_pid: u32, jobs: &[BackgroundJob]) -> Option<Vec<bool>> {
        let shells = tool_shells(&process_watch::descendants(agent_pid).ok()?);
        Some(
            pair_jobs_with_shells(jobs, &shells)
                .iter()
                .map(Option::is_some)
                .collect(),
        )
    }
}

/// ジョブのシェル（Claude Code のツールのシェルの、いちばん上の段）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ToolShell {
    pub(crate) pid: u32,
    pub(crate) command_line: String,
}

fn is_tool_shell(command_line: Option<&str>) -> bool {
    command_line.is_some_and(|line| {
        TOOL_SHELL_MARKERS
            .iter()
            .any(|marker| line.contains(marker))
    })
}

/// 子孫の中から Claude Code のツールのシェルを拾う。シェルの中のシェル（Git Bash は bash → bash の
/// 2 段）は上の段だけ。
pub(crate) fn tool_shells(descendants: &[process_watch::ProcessEntry]) -> Vec<ToolShell> {
    descendants
        .iter()
        .filter(|entry| is_tool_shell(entry.command_line.as_deref()))
        .filter(|entry| {
            !descendants.iter().any(|parent| {
                parent.pid == entry.parent && is_tool_shell(parent.command_line.as_deref())
            })
        })
        .filter_map(|entry| {
            Some(ToolShell {
                pid: entry.pid,
                command_line: entry.command_line.clone()?,
            })
        })
        .collect()
}

/// 英数字だけを小文字で残す（コマンドラインの中では引用符や `\` の付き方が変わるので、それを無視して比べる）。
fn normalized(text: &str) -> String {
    text.chars()
        .filter(char::is_ascii_alphanumeric)
        .map(|character| character.to_ascii_lowercase())
        .collect()
}

/// ジョブごとのシェルの PID（`jobs` と同じ並び・結べなければ `None`）。
///
/// 1. コマンドの本文がコマンドラインに載っていて、載っているシェルが 1 つだけなら結ぶ
/// 2. 残ったジョブと残ったシェルが 1 つずつなら結ぶ（本文が載らない PowerShell）
///
/// それ以外は結ばない（取り違えて早く起こすより、止めずに残す方が安全）。
pub(crate) fn pair_jobs_with_shells(
    jobs: &[BackgroundJob],
    shells: &[ToolShell],
) -> Vec<Option<u32>> {
    let mut pairs: Vec<Option<u32>> = vec![None; jobs.len()];
    let mut used: Vec<u32> = Vec::new();
    let lines: Vec<(u32, String)> = shells
        .iter()
        .map(|shell| (shell.pid, normalized(&shell.command_line)))
        .collect();
    for (index, job) in jobs.iter().enumerate() {
        let Some(needle) = job.command.as_deref().map(normalized) else {
            continue;
        };
        if needle.len() < 3 {
            continue;
        }
        let matches: Vec<u32> = lines
            .iter()
            .filter(|(pid, line)| !used.contains(pid) && line.contains(&needle))
            .map(|(pid, _)| *pid)
            .collect();
        if let [pid] = matches.as_slice() {
            pairs[index] = Some(*pid);
            used.push(*pid);
        }
    }
    let unpaired: Vec<usize> = (0..jobs.len())
        .filter(|index| pairs[*index].is_none())
        .collect();
    let free: Vec<u32> = shells
        .iter()
        .map(|shell| shell.pid)
        .filter(|pid| !used.contains(pid))
        .collect();
    if let ([index], [pid]) = (unpaired.as_slice(), free.as_slice()) {
        pairs[*index] = Some(*pid);
    }
    pairs
}

/// 起こし直したエージェントへ送る知らせの本文。
pub(crate) fn job_notice(job: &BackgroundJob, ended: bool) -> String {
    let command = job
        .command
        .as_deref()
        .map(compact_command)
        .unwrap_or_else(|| i18n::t!("agent.background_job_unknown_command"));
    let output = job
        .output_path
        .clone()
        .unwrap_or_else(|| i18n::t!("agent.background_job_no_output"));
    if ended {
        i18n::t!(
            "agent.background_job_done",
            "id" => &job.id,
            "command" => &command,
            "output" => &output
        )
    } else {
        i18n::t!(
            "agent.background_job_still_running",
            "id" => &job.id,
            "command" => &command,
            "output" => &output,
            "hours" => WATCH_LIMIT.as_secs() / 3600
        )
    }
}

/// 知らせに載せるコマンド（1 行目だけ・長ければ切る）。
fn compact_command(command: &str) -> String {
    const LIMIT: usize = 120;
    let line = command.lines().next().unwrap_or("").trim();
    let more = command.trim().lines().count() > 1;
    let mut text: String = line.chars().take(LIMIT).collect();
    if more || line.chars().count() > LIMIT {
        text.push('…');
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(pid: u32, parent: u32, command_line: &str) -> process_watch::ProcessEntry {
        process_watch::ProcessEntry {
            pid,
            parent,
            command_line: Some(command_line.to_string()),
        }
    }

    fn job(id: &str, command: Option<&str>) -> BackgroundJob {
        BackgroundJob {
            id: id.to_string(),
            tool_call_id: format!("toolu_{id}"),
            command: command.map(str::to_string),
            output_path: Some(format!("C:\\Temp\\tasks\\{id}.output")),
        }
    }

    /// 2026-11-30 に Windows で見たプロセス木の形（claude.exe の下に Git Bash の 2 段と PowerShell の
    /// ランチャー、それに MCP サーバ）。
    #[test]
    fn only_the_top_of_each_tool_shell_is_a_job_shell() {
        let descendants = [
            entry(100, 1, "node claude-agent-acp/dist/index.js"),
            entry(200, 100, "claude.exe --output-format stream-json"),
            entry(
                300,
                200,
                "\"C:\\Program Files\\Git\\bin\\bash.exe\" -c \"source /c/Users/me/.claude/shell-snapshots/snapshot-bash-1.sh && { eval 'sleep 120 && echo \\\"done\\\"' < /dev/null; }\"",
            ),
            entry(
                301,
                300,
                "\"C:\\Program Files\\Git\\usr\\bin\\bash.exe\" -c \"source /c/Users/me/.claude/shell-snapshots/snapshot-bash-1.sh && sleep 120\"",
            ),
            entry(
                400,
                200,
                "C:\\WINDOWS\\System32\\cmd.exe /d /s /c \"\"pwsh.exe\" -NoProfile -Command \"$__claudeCodeScript = $env:CLAUDE_CODE_SHELL_LAUNCHER_SCRIPT; Invoke-Expression $__claudeCodeScript\"\"",
            ),
            entry(
                500,
                200,
                "C:\\WINDOWS\\System32\\cmd.exe /c npx -y some-mcp-server",
            ),
        ];
        let shells = tool_shells(&descendants);
        assert_eq!(
            shells.iter().map(|shell| shell.pid).collect::<Vec<_>>(),
            vec![300, 400],
            "MCP サーバのシェルは目印を持たない・bash の 2 段目は数えない"
        );
    }

    #[test]
    fn jobs_are_paired_by_their_command_or_by_being_the_only_ones_left() {
        let shells = [
            ToolShell {
                pid: 300,
                command_line: "bash -c \"source ~/.claude/shell-snapshots/s.sh && { eval 'cargo build --release' < /dev/null; }\"".into(),
            },
            ToolShell {
                pid: 400,
                command_line: "cmd.exe /c pwsh -Command $env:CLAUDE_CODE_SHELL_LAUNCHER_SCRIPT".into(),
            },
        ];
        let jobs = [
            job("b1", Some("Start-Sleep -Seconds 90")),
            job("b2", Some("cargo build \"--release\"")),
        ];
        assert_eq!(
            pair_jobs_with_shells(&jobs, &shells),
            vec![Some(400), Some(300)],
            "本文の載る bash は本文で、載らない PowerShell は残りの 1 対 1 で結ぶ"
        );

        let two_powershell = [
            ToolShell {
                pid: 400,
                command_line: "pwsh $env:CLAUDE_CODE_SHELL_LAUNCHER_SCRIPT".into(),
            },
            ToolShell {
                pid: 401,
                command_line: "pwsh $env:CLAUDE_CODE_SHELL_LAUNCHER_SCRIPT".into(),
            },
        ];
        assert_eq!(
            pair_jobs_with_shells(
                &[job("b1", Some("a")), job("b2", Some("b"))],
                &two_powershell
            ),
            vec![None, None],
            "どれがどれか分からなければ結ばない"
        );
        assert_eq!(
            pair_jobs_with_shells(&[job("b1", Some("sleep 9"))], &[]),
            vec![None],
            "シェルが無ければ結ばない"
        );
    }

    #[test]
    fn the_notice_names_the_job_the_command_and_the_output() {
        let job = job("bkhr4i1qy", Some("cargo build --release\nmore"));
        let done = job_notice(&job, true);
        assert!(done.contains("bkhr4i1qy"), "{done}");
        assert!(done.contains("cargo build --release…"), "{done}");
        assert!(done.contains("C:\\Temp\\tasks\\bkhr4i1qy.output"), "{done}");
        let waiting = job_notice(&job, false);
        assert_ne!(done, waiting);
        assert!(waiting.contains("2"), "上限の時間を言う: {waiting}");
    }
}
