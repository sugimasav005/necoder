//! background — **バックグラウンドで走り続けるジョブ**（Claude Code の `run_in_background` の Bash /
//! PowerShell と `Monitor`）を、ツール呼び出しの実引数と結果の文から見分ける。
//!
//! ジョブはターンが終わっても走り続け、終わるとエージェントへ `<task-notification>` が届いて
//! エージェントが自分で 1 ターン回す。エージェントを止めるとこの知らせが届かなくなるので、UI
//! （agent_panel の idle）はジョブを待っているスレッドを見分けて扱いを変える。
//!
//! 材料は 2 つ:
//! - 実引数（rawInput）の `command` と `run_in_background: true`（[`shell_input`]）
//! - 結果の文。Claude Code は ID と出力先を決まった文で返す（[`background_job`]）:
//!   - `Command running in background with ID: <id>. Output is being written to: <path>. …`
//!   - `Command was manually backgrounded by user with ID: <id>. Output is being written to: <path>.`
//!   - `Command was moved to the background (ID: <id>) …. Output is being written to: <path>.`
//!     （時間切れで後ろへ回った物を含む。この時 `run_in_background` は立っていない）
//!   - `Monitor started (task <id>, …). You will be notified on each event. …`（出力先は無い）
//!
//! ACP は道具の名前を運ばないので、道具の種類ではなく**文の書き出し**で見分ける。前で走った
//! コマンドが同じ文を出力しても、文の書き出しが決まった形でなければジョブにしない。

/// シェルを走らせる道具の実引数（rawInput の `command` が文字列の時だけ作る）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShellInput {
    /// 走らせるコマンド（エージェントが書いたそのもの）。
    pub command: String,
    /// `run_in_background: true` で頼まれた。
    pub run_in_background: bool,
}

/// バックグラウンドで走り続けるジョブ 1 つ。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackgroundJob {
    /// Claude Code のジョブ ID（`bkhr4i1qy` など。`<task-notification>` の `<task-id>` と同じ）。
    pub id: String,
    /// ジョブを始めたツール呼び出しの相関 ID。
    pub tool_call_id: String,
    /// 走らせたコマンド（実引数が届いていなければ `None`）。
    pub command: Option<String>,
    /// 出力の書き先（Monitor には無い）。
    pub output_path: Option<String>,
}

/// rawInput からシェルの実引数を取り出す。`command` が文字列でなければ `None`。
pub fn shell_input(raw_input: Option<&serde_json::Value>) -> Option<ShellInput> {
    let input = raw_input?.as_object()?;
    let command = input.get("command")?.as_str()?.trim();
    if command.is_empty() {
        return None;
    }
    Some(ShellInput {
        command: command.to_string(),
        run_in_background: input
            .get("run_in_background")
            .and_then(|value| value.as_bool())
            == Some(true),
    })
}

const WRITTEN_TO: &str = "Output is being written to: ";

/// ツールの結果の文から、バックグラウンドで走り続けるジョブを取り出す。決まった文で始まらない結果・
/// ID の読めない結果は `None`。`Command running in background` の形は `run_in_background` で頼んだ
/// 呼び出しの結果だけを認める（前で走ったコマンドがたまたま同じ文を出しても取り違えない）。
pub fn background_job(
    tool_call_id: &str,
    shell: Option<&ShellInput>,
    result: &str,
) -> Option<BackgroundJob> {
    let text = without_fence(result);
    let id = if let Some(rest) = text.strip_prefix("Command running in background with ID: ") {
        if !shell.is_some_and(|shell| shell.run_in_background) {
            return None;
        }
        id_until(rest, &['.', ' ', '\n'])
    } else if let Some(rest) =
        text.strip_prefix("Command was manually backgrounded by user with ID: ")
    {
        id_until(rest, &['.', ' ', '\n'])
    } else if text.starts_with("Command was moved to the background (ID: ")
        || (text.starts_with("Command did not complete within its ")
            && text.contains("moved to the background (ID: "))
    {
        let start = text.find("(ID: ")? + "(ID: ".len();
        id_until(&text[start..], &[')'])
    } else {
        // 決まった文で始まらない結果はジョブではない。
        let rest = text.strip_prefix("Monitor started (task ")?;
        id_until(rest, &[',', ')'])
    }?;
    Some(BackgroundJob {
        id,
        tool_call_id: tool_call_id.to_string(),
        command: shell.map(|shell| shell.command.clone()),
        output_path: output_path(text),
    })
}

/// claude-agent-acp はコマンドの結果を `` ```console `` の囲みで送る（端末を持たないクライアント向け）。
/// 囲みの開きの行を外す（閉じは文の後ろなので読み方に響かない）。
fn without_fence(result: &str) -> &str {
    let text = result.trim_start();
    if text.starts_with("```") {
        let body = text.find('\n').map_or("", |newline| &text[newline + 1..]);
        body.trim_start()
    } else {
        text
    }
}

/// `end` のどれかの手前までを ID として読む。英数字と `-` `_` だけの空でない並びでなければ `None`。
fn id_until(text: &str, end: &[char]) -> Option<String> {
    let id = &text[..text.find(end).unwrap_or(text.len())];
    let valid = !id.is_empty()
        && id
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || "-_".contains(character));
    valid.then(|| id.to_string())
}

/// `Output is being written to: <path>.` の `<path>`。文末の `.` は外す（パスの中の `.` は残す）。
/// パスに空白が入り得る（Windows のユーザー名など）ので、`.output` で終わる所を優先して探す。
fn output_path(text: &str) -> Option<String> {
    let start = text.find(WRITTEN_TO)? + WRITTEN_TO.len();
    let rest = &text[start..];
    let line = &rest[..rest.find('\n').unwrap_or(rest.len())];
    let path = if let Some(end) = line.find(".output") {
        &line[..end + ".output".len()]
    } else {
        // 文の区切り（". " か行末の "."）まで。
        let end = line.find(". ").unwrap_or(line.len());
        line[..end].trim_end_matches('.')
    };
    let path = path.trim();
    (!path.is_empty()).then(|| path.to_string())
}

/// `usage_update._meta["_claude/origin"].kind == "task-notification"`（ジョブの知らせで回ったターン）か。
pub fn is_task_notification_origin(
    meta: Option<&serde_json::Map<String, serde_json::Value>>,
) -> bool {
    meta.and_then(|meta| meta.get("_claude/origin"))
        .and_then(|origin| origin.get("kind"))
        .and_then(|kind| kind.as_str())
        == Some("task-notification")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn background_shell(command: &str) -> ShellInput {
        shell_input(Some(&json!({
            "command": command,
            "description": "build",
            "run_in_background": true
        })))
        .expect("command がある")
    }

    #[test]
    fn the_raw_input_names_the_command_and_the_background_flag() {
        assert_eq!(
            background_shell("cargo build --release"),
            ShellInput {
                command: "cargo build --release".into(),
                run_in_background: true
            }
        );
        let foreground = shell_input(Some(&json!({"command": "ls"}))).expect("command がある");
        assert!(!foreground.run_in_background);
        assert_eq!(
            shell_input(Some(&json!({"command": "ls", "run_in_background": "true"})))
                .map(|shell| shell.run_in_background),
            Some(false),
            "真偽値でなければ頼んでいない"
        );
        assert!(shell_input(Some(&json!({"file_path": "/tmp/a"}))).is_none());
        assert!(shell_input(Some(&json!({"command": "  "}))).is_none());
        assert!(shell_input(None).is_none());
    }

    /// 実際の結果の文（2026-11-30 の会話記録・Windows のパスに空白が入らない形と入る形）。
    #[test]
    fn a_background_result_gives_the_id_and_the_output_path() {
        let shell = background_shell("cargo build --release -p necoder");
        let job = background_job(
            "toolu_01",
            Some(&shell),
            "Command running in background with ID: bkhr4i1qy. Output is being written to: \
             C:\\Users\\msugi\\AppData\\Local\\Temp\\claude\\04eca8d5\\tasks\\bkhr4i1qy.output. \
             You will be notified when it completes. To check interim output, use Read on that file path.",
        )
        .expect("ジョブ");
        assert_eq!(
            job,
            BackgroundJob {
                id: "bkhr4i1qy".into(),
                tool_call_id: "toolu_01".into(),
                command: Some("cargo build --release -p necoder".into()),
                output_path: Some(
                    "C:\\Users\\msugi\\AppData\\Local\\Temp\\claude\\04eca8d5\\tasks\\bkhr4i1qy.output"
                        .into()
                ),
            }
        );

        let spaced = background_job(
            "toolu_02",
            Some(&shell),
            "Command running in background with ID: b2. Output is being written to: \
             /Users/Jane Doe/tmp/tasks/b2.output.",
        )
        .expect("ジョブ");
        assert_eq!(
            spaced.output_path.as_deref(),
            Some("/Users/Jane Doe/tmp/tasks/b2.output"),
            "パスの空白は残し、文末の . は外す"
        );
    }

    /// ACP では `` ```console `` の囲みに入って届く（claude-agent-acp の端末を持たないクライアント向け）。
    #[test]
    fn the_console_fence_of_the_adapter_is_looked_through() {
        let shell = background_shell("sleep 90");
        let job = background_job(
            "toolu_03",
            Some(&shell),
            "```console\nCommand running in background with ID: b9x. Output is being written to: \
             /tmp/claude/tasks/b9x.output. You will be notified when it completes.\n```",
        )
        .expect("囲みの中のジョブ");
        assert_eq!(job.id, "b9x");
        assert_eq!(
            job.output_path.as_deref(),
            Some("/tmp/claude/tasks/b9x.output")
        );
    }

    #[test]
    fn commands_moved_to_the_background_are_jobs_without_the_flag() {
        let foreground = shell_input(Some(&json!({"command": "cargo test"}))).expect("command");
        let timed_out = background_job(
            "t1",
            Some(&foreground),
            "Command did not complete within its 120s timeout and was moved to the background \
             (ID: bkzklre1p). Output is being written to: C:\\Temp\\tasks\\bkzklre1p.output. \
             You will be notified when it completes.",
        )
        .expect("時間切れで後ろへ回った");
        assert_eq!(timed_out.id, "bkzklre1p");
        assert_eq!(timed_out.command.as_deref(), Some("cargo test"));
        assert_eq!(
            timed_out.output_path.as_deref(),
            Some("C:\\Temp\\tasks\\bkzklre1p.output")
        );

        let moved = background_job(
            "t2",
            Some(&foreground),
            "Command was moved to the background (ID: b7) after running for 30s. \
             Output is being written to: /tmp/tasks/b7.output.",
        )
        .expect("後ろへ回した");
        assert_eq!(moved.id, "b7");

        let by_user = background_job(
            "t3",
            None,
            "Command was manually backgrounded by user with ID: b8. Output is being written to: /tmp/tasks/b8.output.",
        )
        .expect("人が後ろへ回した");
        assert_eq!(by_user.id, "b8");
        assert_eq!(
            by_user.command, None,
            "実引数が届いていなければコマンドは分からない"
        );
    }

    #[test]
    fn a_monitor_is_a_job_without_an_output_file() {
        let shell = shell_input(Some(
            &json!({"command": "tail -f log", "description": "watch"}),
        ))
        .expect("command");
        let job = background_job(
            "m1",
            Some(&shell),
            "Monitor started (task bm3x9, timeout 300000ms). You will be notified on each event. \
             Keep working — do not poll or sleep.",
        )
        .expect("Monitor");
        assert_eq!(job.id, "bm3x9");
        assert_eq!(job.output_path, None);
    }

    #[test]
    fn ordinary_output_is_not_a_job() {
        let foreground = shell_input(Some(&json!({"command": "cat notes.txt"}))).expect("command");
        assert!(
            background_job(
                "f1",
                Some(&foreground),
                "Command running in background with ID: fake. Output is being written to: /tmp/x.output."
            )
            .is_none(),
            "run_in_background で頼んでいない呼び出しがこの文を出しても、ジョブにしない"
        );
        let shell = background_shell("make");
        assert!(background_job("f2", Some(&shell), "build ok").is_none());
        assert!(
            background_job(
                "f3",
                Some(&shell),
                "log: Command running in background with ID: b1. Output is being written to: /tmp/b1.output."
            )
            .is_none(),
            "文の途中に出ても認めない（書き出しで見分ける）"
        );
        assert!(
            background_job(
                "f4",
                Some(&shell),
                "Command running in background with ID: . Output is being written to: /tmp/b1.output."
            )
            .is_none(),
            "ID の読めない文は認めない"
        );
    }

    #[test]
    fn only_the_task_notification_origin_counts() {
        let meta = |value: serde_json::Value| value.as_object().cloned();
        assert!(is_task_notification_origin(
            meta(json!({"_claude/origin": {"kind": "task-notification"}})).as_ref()
        ));
        assert!(!is_task_notification_origin(
            meta(json!({"_claude/origin": {"kind": "scheduled-trigger"}})).as_ref()
        ));
        assert!(!is_task_notification_origin(
            meta(json!({"_claude/model": "x"})).as_ref()
        ));
        assert!(!is_task_notification_origin(None));
    }
}
