//! seat — 決まった道具だけを使う**席**（FLEET-V2 §5.8・Fleet の Captain が座る）。
//!
//! AgentPanel は Fleet を知らない。席は「このスレッドには、この MCP の道具だけを渡し、権限の問いには
//! necoder が決まりで答える」という汎用の仕組みで、中身（どの道具か・断った時の文言）は呼び手が詰める。
//! Chat の裁定（`chat.rs`）と同じ作法で、**人間には何も聞かない**（体感は Bypass と同じ静かさ）。
//!
//! 1. **セッションの作り方** — 権限モードを「聞いてくる」モードに固定し、MCP は席のものだけを渡す
//! 2. **権限** — 読む・探す・考える・fetch と席の道具は許可、編集・削除・移動・shell・他の道具は拒否。
//!    読み取り専用の席だけは、読むだけと判定できる shell（`cat` / `rg` / `git diff` …）を通す（Codex が周りを読むため）
//! 3. **見張り** — 編集・削除・移動の道具が**完了した**ら（許可を求めずに実行された＝決まりの漏れ）、
//!    ターンを止めて知らせる。shell は安全な読み取りコマンドを聞かずに通すエージェントがあるので
//!    見張りに入れない（止めすぎる）。shell の危険は権限の問いで断る
//! 4. **付け替え** — 同じ名前の席はパネルに 1 つ。人が改名したら席を外す。席のスレッドの名前は固定で、エージェントの
//!    会話名や自動の名付けでは変わらない（印は DB に残り、再起動の後も守る）
//! 5. **交代** — 会話を捨て、次の送信で新しいセッションを始める（席の持ち主は状態を台帳に置くので失うものが無い）
//!
//! 実験（JOURNAL 2026-09-24）: MCP だけを持たせた Captain は 3 回とも道具だけで采配し、編集も shell も
//! 試さなかった。席の決まりはその振る舞いを**前提にしない**ための関所（長い会話・他のエージェントへの保険）。

use super::*;
use acp_client::ToolCallKind;

/// 席の決まり。
#[derive(Debug, Clone, PartialEq)]
pub struct SeatPolicy {
    /// 席の名前（同じ名前の席はパネルに 1 つ。付け替えると前のスレッドから外れる）。
    pub id: &'static str,
    /// このスレッドのセッションへ渡す MCP サーバ。ユーザー設定の MCP サーバの**代わりに**これだけを渡す。
    pub mcp_servers: Vec<acp_client::mcp::McpServerConfig>,
    /// 許可する道具の名前。種類の分からない呼び出し（MCP の道具）は、タイトルにこの名前を含む時だけ許可する。
    pub allowed_tools: Vec<String>,
    /// 断った時に transcript へ出す 1 行の頭（後ろに道具のタイトルを付ける）。
    pub denied_notice: String,
    /// 決まりの漏れ（許可を求めずに編集された）を見つけた時に transcript へ出す 1 行の頭。
    pub violation_notice: String,
    /// 読み取り専用の席（AI Review のレビュー担当・FLEET-V2 §4.5）。権限の問いで断るだけでなく、書く道具を
    /// セッションの作り方の段階でモデルへ見せない（[`acp_client::preset::forbid_writes`]）。
    pub read_only: bool,
}

/// 名前で予約した席（FLEET-V2 §5.8）。席（[`SeatPolicy`]）はメモリにだけあり、再起動で戻ったスレッドは
/// 席を持たない。席の持ち主が呼び出しの契機（⌘0・wake）で付け直すのを待つと、その前に立ったセッション
/// （表示中のタブの先張り・「再開」・タブへの直接の送信）は席の MCP を持たずに `session/load` / `--resume`
/// で起き、道具が見つからない（2026-12-03・再起動後の remote の Captain）。そこで持ち主は名前と解決の
/// 手段を予約しておき、パネルは**セッションを立てる前に**解決して席を付ける。
#[derive(Clone)]
pub struct SeatClaim {
    /// 席の名前（[`SeatPolicy::id`]）。
    pub seat_id: &'static str,
    /// 席に座るスレッドの名前（表示言語を切り替えた後の前の言語の名前も含める）。席の持ち主の記録が無い時
    /// （記録する前の版の DB）だけ、これで探す（[`AgentPanel::seat_holder`]）。
    pub names: Vec<String>,
    /// 今の席の決まり。通信しない・他の Entity を読まない（パネルの update の中で呼ぶ）。
    pub resolve: Rc<dyn Fn(&App) -> SeatResolution>,
}

impl std::fmt::Debug for SeatClaim {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("SeatClaim")
            .field("names", &self.names)
            .finish_non_exhaustive()
    }
}

/// [`SeatClaim::resolve`] の答え。
#[derive(Debug, Clone, PartialEq)]
pub enum SeatResolution {
    /// 席は空いていない（例: Captain が未任命）。普通のスレッドとして立てる。
    Free,
    /// この決まりで席に座らせてから立てる。
    Seat(SeatPolicy),
    /// 席に座らせるべきだが今は付けられない（例: remote の中継口がまだ無い）。席の無いセッションは
    /// 立てない（道具の無いまま話させない）。文言は送信の失敗として transcript に出る。
    Unavailable(String),
}

/// 席のスレッドで走っている道具 1 本（見張りと、題名の無い許可要求の突き合わせに使う）。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct SeatToolCall {
    kind: Option<ToolCallKind>,
    title: String,
}

/// 席で使う「聞いてくる」権限モード（エージェントが広告する mode id）。分からないエージェントは `None`
/// ＝エージェントの既定のまま（それでも権限の問いには席の決まりで答え、見張りも効く）。
///
/// Claude Code の `default` は編集・shell・MCP の道具の前に許可を求める。Codex の `read-only` は
/// 書き込みの前に許可を求める（codex-acp の README: `read-only` / `agent` / `agent-full-access`）。
pub fn seat_permission_mode(agent_label: &str) -> Option<&'static str> {
    match acp_client::AgentKind::by_label(agent_label)?.id {
        "claude" => Some("default"),
        "codex" => Some("read-only"),
        _ => None,
    }
}

/// 題名に席の道具の名前を含むか（`mcp__necoder__fleet_list_tasks` / `mcp.necoder.fleet_list_tasks` の両方の綴り）。
fn names_a_seat_tool(seat: &SeatPolicy, title: &str) -> bool {
    seat.allowed_tools
        .iter()
        .any(|tool| title.contains(tool.as_str()))
}

/// 権限の問いの裁定（純粋関数・テスト用に切り出す）。`true` = 許可。
/// `mcp_tool` = MCP の道具への承認（codex-acp は種別「実行」で送る）。その時は種別でなく題名で決める。
/// `command` = shell の承認の実コマンド（rawInput の `command`）。読み取り専用の席では、読むだけと
/// 判定できるコマンド（[`is_read_only_shell_command`]）に限って shell を通す。Codex はファイルを読むのにも
/// shell（`cat` / `rg` / `sed -n` / `git diff` …）を使うので、一律に断ると差分の外を読めない。
/// 題名は使わない（codex-acp の承認の題名は「Run command」「Read file」程度で、コマンドを表さない）。
fn seat_allows(
    seat: &SeatPolicy,
    kind: Option<ToolCallKind>,
    title: &str,
    command: Option<&str>,
    mcp_tool: bool,
) -> bool {
    if mcp_tool {
        return names_a_seat_tool(seat, title);
    }
    match kind {
        Some(
            ToolCallKind::Read | ToolCallKind::Search | ToolCallKind::Think | ToolCallKind::Fetch,
        ) => true,
        Some(ToolCallKind::Execute) => {
            seat.read_only && command.is_some_and(is_read_only_shell_command)
        }
        Some(ToolCallKind::Edit | ToolCallKind::Delete | ToolCallKind::Move) => false,
        Some(ToolCallKind::Other) | None => names_a_seat_tool(seat, title),
    }
}

/// 許可要求の rawInput（整形 JSON）から shell のコマンド文字列を取り出す（codex-acp は `command` に
/// `bash -lc` を外した文字列を入れる）。
fn shell_command_of(raw_input: Option<&str>) -> Option<String> {
    let input: serde_json::Value = serde_json::from_str(raw_input?).ok()?;
    input.get("command")?.as_str().map(str::to_string)
}

/// shell のコマンドが**読むだけ**と判定できるか（読み取り専用の席・AI Review の Codex）。
///
/// 判定できないものは全部 `false`（許可リスト方式）。`|` `&&` `||` `;` 改行でつないだ各段が全部
/// 読むだけのコマンドの時だけ `true`。書き込みにつながる構文は丸ごと断る:
/// - リダイレクト（`/dev/null` へ捨てる `2>/dev/null` と fd の付け替え `2>&1` だけは可）・`<` の入力
/// - コマンド置換（`` ` `` / `$(`）・変数展開（`$NAME` 等。中身次第で `-i` に化けうる）・サブシェル・`&` の背景実行
/// - 先頭の環境変数の代入（`LD_PRELOAD=…`）・パス付きのコマンド名
fn is_read_only_shell_command(command: &str) -> bool {
    let Some(segments) = split_shell_segments(command) else {
        return false;
    };
    let mut any = false;
    for words in &segments {
        if words.is_empty() {
            continue;
        }
        if !is_read_only_program(words) {
            return false;
        }
        any = true;
    }
    any
}

/// コマンド文字列を、つなぎ（`|` `&&` `||` `;` 改行）で区切った段ごとの語の並びにする。
/// 書き込みにつながりうる構文・読み切れない構文に出会ったら `None`。
fn split_shell_segments(command: &str) -> Option<Vec<Vec<String>>> {
    let mut segments: Vec<Vec<String>> = vec![Vec::new()];
    let mut word = String::new();
    let mut in_word = false;
    let mut chars = command.chars().peekable();

    fn finish_word(segments: &mut [Vec<String>], word: &mut String, in_word: &mut bool) {
        if *in_word {
            if let Some(last) = segments.last_mut() {
                last.push(std::mem::take(word));
            }
            *in_word = false;
        }
    }

    while let Some(character) = chars.next() {
        match character {
            ' ' | '\t' => finish_word(&mut segments, &mut word, &mut in_word),
            '\n' | ';' => {
                finish_word(&mut segments, &mut word, &mut in_word);
                segments.push(Vec::new());
            }
            '|' => {
                finish_word(&mut segments, &mut word, &mut in_word);
                // `||` も `|&`（stderr ごとのパイプ）も段の区切りとして同じに扱う。
                if matches!(chars.peek(), Some('|' | '&')) {
                    chars.next();
                }
                segments.push(Vec::new());
            }
            '&' => {
                finish_word(&mut segments, &mut word, &mut in_word);
                match chars.next() {
                    Some('&') => segments.push(Vec::new()),
                    // `&>/dev/null`（stdout と stderr を捨てる）。
                    Some('>') => {
                        if chars.peek() == Some(&'>') {
                            chars.next();
                        }
                        if !redirect_target_is_dev_null(&mut chars) {
                            return None;
                        }
                    }
                    // 単独の `&`（背景実行）は読み切れない。
                    _ => return None,
                }
            }
            '>' => {
                // 直前の語が数字だけならそれは fd（`2>`）。語として残さない。
                if in_word && !word.is_empty() && word.chars().all(|digit| digit.is_ascii_digit()) {
                    word.clear();
                    in_word = false;
                } else {
                    finish_word(&mut segments, &mut word, &mut in_word);
                }
                match chars.peek() {
                    Some('>' | '|') => {
                        chars.next();
                        if !redirect_target_is_dev_null(&mut chars) {
                            return None;
                        }
                    }
                    // fd の付け替え（`2>&1`）は書き込みではない。`>&file` は断る。
                    Some('&') => {
                        chars.next();
                        let mut digits = 0;
                        while chars.peek().is_some_and(|digit| digit.is_ascii_digit()) {
                            chars.next();
                            digits += 1;
                        }
                        if digits == 0 {
                            return None;
                        }
                    }
                    _ => {
                        if !redirect_target_is_dev_null(&mut chars) {
                            return None;
                        }
                    }
                }
            }
            '\'' => {
                in_word = true;
                loop {
                    match chars.next()? {
                        '\'' => break,
                        literal => word.push(literal),
                    }
                }
            }
            '"' => {
                in_word = true;
                loop {
                    match chars.next()? {
                        '"' => break,
                        '\\' => word.push(chars.next()?),
                        '`' => return None,
                        '$' if expands(chars.peek()) => return None,
                        literal => word.push(literal),
                    }
                }
            }
            '\\' => {
                in_word = true;
                word.push(chars.next()?);
            }
            '`' | '<' | '(' | ')' => return None,
            '$' if expands(chars.peek()) => return None,
            '#' if !in_word => return None,
            literal => {
                in_word = true;
                word.push(literal);
            }
        }
    }
    finish_word(&mut segments, &mut word, &mut in_word);
    Some(segments)
}

/// `$` の後ろが展開になる文字か（`$NAME` `${…}` `$(…)` `$1` `$@` 等）。正規表現の行末の `$` は展開でない。
fn expands(next: Option<&char>) -> bool {
    next.is_some_and(|next| {
        next.is_ascii_alphanumeric()
            || matches!(
                next,
                '_' | '{' | '(' | '@' | '*' | '#' | '?' | '$' | '!' | '-'
            )
    })
}

/// リダイレクトの行き先が `/dev/null` か（空白を飛ばして、引用無しの 1 語を読む）。
fn redirect_target_is_dev_null(chars: &mut std::iter::Peekable<std::str::Chars<'_>>) -> bool {
    while chars
        .peek()
        .is_some_and(|space| *space == ' ' || *space == '\t')
    {
        chars.next();
    }
    let mut target = String::new();
    while let Some(&character) = chars.peek() {
        if character.is_whitespace() || matches!(character, '|' | '&' | ';' | '>' | '<') {
            break;
        }
        target.push(character);
        chars.next();
    }
    target == "/dev/null"
}

/// 1 段のコマンド（語の並び）が読むだけか。知らないコマンドは `false`。
fn is_read_only_program(words: &[String]) -> bool {
    let Some((program, arguments)) = words.split_first() else {
        return false;
    };
    let has = |flags: &[&str]| {
        arguments.iter().any(|argument| {
            flags.iter().any(|flag| {
                argument == flag
                    || (flag.starts_with("--") && argument.starts_with(&format!("{flag}=")))
            })
        })
    };
    match program.as_str() {
        // 引数に関わらず読むだけ。
        "cat" | "head" | "tail" | "ls" | "wc" | "nl" | "stat" | "du" | "pwd" | "echo"
        | "printf" | "grep" | "egrep" | "fgrep" | "diff" | "cmp" | "comm" | "cut" | "tr"
        | "column" | "basename" | "dirname" | "realpath" | "readlink" | "which" | "true" | "cd"
        | "jq" => true,
        // `--pre` は検索の前に任意のコマンドを走らせる。
        "rg" => !arguments
            .iter()
            .any(|argument| argument.starts_with("--pre")),
        // `-o` は結果をファイルへ書く。
        "sort" => !arguments.iter().any(|argument| {
            argument.starts_with("--output")
                || (argument.starts_with('-')
                    && !argument.starts_with("--")
                    && argument.contains('o'))
        }),
        "tree" => !arguments.iter().any(|argument| argument == "-o"),
        // 2 つ目の名前は出力先のファイルになる。
        "uniq" => {
            arguments
                .iter()
                .filter(|argument| !argument.starts_with('-'))
                .count()
                <= 1
        }
        "find" => !has(&[
            "-exec", "-execdir", "-ok", "-okdir", "-delete", "-fprint", "-fprint0", "-fprintf",
            "-fls",
        ]),
        "fd" | "fdfind" => !has(&["-x", "--exec", "-X", "--exec-batch"]),
        "sed" => is_read_only_sed(arguments),
        "git" => is_read_only_git(arguments),
        _ => false,
    }
}

/// `sed -n '1,200p' file` の形だけ（`-n` 必須・スクリプトは行番号と `p` だけ）。`-i` は書き込み、
/// スクリプトの `w` / `e` はファイルへの書き込み・コマンドの実行になるので、それ以外のスクリプトは断る。
fn is_read_only_sed(arguments: &[String]) -> bool {
    let printing_script = |script: &str| {
        !script.trim().is_empty()
            && script.chars().all(|character| {
                character.is_ascii_digit()
                    || matches!(character, ',' | '$' | 'p' | ';' | ' ' | '{' | '}')
            })
    };
    let mut quiet = false;
    let mut scripts = Vec::new();
    let mut operands = Vec::new();
    let mut iterator = arguments.iter();
    while let Some(argument) = iterator.next() {
        match argument.as_str() {
            "-n" | "--quiet" | "--silent" => quiet = true,
            "-E" | "-r" | "--regexp-extended" | "-u" | "--unbuffered" | "-s" | "--separate"
            | "-z" | "--null-data" => {}
            "-ne" => {
                quiet = true;
                scripts.push(iterator.next());
            }
            "-e" => scripts.push(iterator.next()),
            "--" => operands.extend(iterator.by_ref()),
            option if option.starts_with('-') && option != "-" => return false,
            _ => operands.push(argument),
        }
    }
    if scripts.is_empty() {
        let Some((script, _)) = operands.split_first() else {
            return false;
        };
        scripts.push(Some(*script));
    }
    quiet
        && scripts
            .iter()
            .all(|script| script.is_some_and(|script| printing_script(script)))
}

/// 読むだけの git サブコマンド。`-c`（設定で pager や外部 diff を差し替えられる）・`--output`（diff を
/// ファイルへ書く）・`--ext-diff`・`-O`（ファイルを pager で開く）は断る。
fn is_read_only_git(arguments: &[String]) -> bool {
    let mut iterator = arguments.iter();
    let subcommand = loop {
        let Some(argument) = iterator.next() else {
            return false;
        };
        match argument.as_str() {
            "--no-pager" | "-P" | "--no-optional-locks" => {}
            "-C" => {
                if iterator.next().is_none() {
                    return false;
                }
            }
            option if option.starts_with('-') => return false,
            subcommand => break subcommand,
        }
    };
    let rest: Vec<&String> = iterator.collect();
    let forbidden = rest.iter().any(|argument| {
        argument.starts_with("--output")
            || argument.as_str() == "--ext-diff"
            || argument.as_str() == "-O"
            || argument.starts_with("--open-files-in-pager")
    });
    if forbidden {
        return false;
    }
    match subcommand {
        "diff" | "log" | "show" | "status" | "blame" | "grep" | "ls-files" | "ls-tree"
        | "rev-parse" | "merge-base" | "cat-file" | "shortlog" | "describe" | "rev-list"
        | "name-rev" | "whatchanged" => true,
        // 一覧だけ（名前を渡すと作る・`-D` で消す）。
        "branch" => rest.iter().all(|argument| {
            matches!(
                argument.as_str(),
                "--show-current" | "-a" | "--all" | "-r" | "--remotes" | "-v" | "-vv" | "--list"
            )
        }),
        _ => false,
    }
}

/// 見張りの対象（完了したら決まりの漏れ）。
fn is_writing_tool(kind: ToolCallKind) -> bool {
    matches!(
        kind,
        ToolCallKind::Edit | ToolCallKind::Delete | ToolCallKind::Move
    )
}

impl AgentPanel {
    /// スレッドを席にする。同じ名前の席を持つ他のスレッドからは外す（前置きも一緒に）。
    /// 権限モードの表示も席のモードへ寄せる（ピルが Bypass のままだと決まりと食い違って見える）。
    /// 名前も固定する（[`Self::pin_thread_name`]）。
    pub fn assign_seat(&mut self, index: usize, policy: SeatPolicy, cx: &mut Context<Self>) {
        self.pin_thread_name(index);
        self.record_seat(index, policy.id);
        if self
            .threads
            .get(index)
            .and_then(|thread| thread.seat.as_ref())
            .is_some_and(|seat| *seat == policy)
        {
            return;
        }
        let mut cleared = Vec::new();
        for (other, thread) in self.threads.iter_mut().enumerate() {
            if other != index
                && thread
                    .seat
                    .as_ref()
                    .is_some_and(|seat| seat.id == policy.id)
            {
                thread.seat = None;
                cleared.push(thread.id.clone());
            }
        }
        for id in cleared {
            self.prompt_context.remove(&id);
        }
        if let Some(thread) = self.threads.get_mut(index) {
            if let Some(mode) = seat_permission_mode(&thread.agent) {
                thread.permission_mode = SharedString::from(mode);
                thread.current_mode_id = SharedString::from(mode);
            }
            thread.seat = Some(policy);
        }
        cx.notify();
    }

    /// 名前で席を予約する（[`SeatClaim`]）。予約した時点で、席の持ち主（[`Self::seat_holder`]）に席が無ければ付ける
    /// （もう立っているセッションは、次の送信で席の決まりで立て直る）。`None` で予約を外す
    /// （付いている席はそのまま）。
    ///
    /// 席の持ち主は、席をまだ付けられなくても名前を固定する。印を残していなかった版の DB から戻った
    /// Captain も、ここで守られる（席が付く前に会話名が届くと、名前で引き当てられなくなる）。
    pub fn set_seat_claim(&mut self, claim: Option<SeatClaim>, cx: &mut Context<Self>) {
        self.seat_claim = claim;
        let Some(index) = self.claimed_thread() else {
            return;
        };
        self.pin_thread_name(index);
        // 今は付けられない予約（中継口がまだ無い等）はここでは黙る。セッションを立てる時に
        // もう一度解決し、付けられなければ送信の失敗として理由を出す。
        self.claim_seat_before_session(index, cx).ok();
    }

    /// スレッドの名前を固定する（エージェントの会話名・自動の名付けで上書きしない）。印は DB にも残し、再起動の後も守る。
    pub(crate) fn pin_thread_name(&mut self, index: usize) {
        let newly_pinned = self
            .threads
            .get_mut(index)
            .is_some_and(|thread| !std::mem::replace(&mut thread.name_is_custom, true));
        if newly_pinned {
            self.persist_custom_name(index);
        }
    }

    /// 予約された席の持ち主。
    fn claimed_thread(&self) -> Option<usize> {
        let claim = self.seat_claim.as_ref()?;
        self.seat_holder(claim.seat_id, &claim.names)
    }

    /// 席の持ち主のスレッド: 今座っている物 → 記録した id の物 → 記録が無い時だけ `names` の物（探すだけ）。
    /// 記録のスレッドがパネルに無ければ（閉じた）`None` — 同じ名前の普通のスレッドを持ち主にしない。
    pub fn seat_holder(&self, seat_id: &str, names: &[String]) -> Option<usize> {
        self.seat_thread(seat_id)
            .or_else(|| match self.seat_records.get(seat_id) {
                Some(id) => self.thread_index_by_id(id),
                None => names.iter().find_map(|name| self.thread_index_named(name)),
            })
    }

    /// 席の持ち主の記録があるか（そのスレッドを閉じた後も真）。
    pub fn has_seat_record(&self, seat_id: &str) -> bool {
        self.seat_records.contains_key(seat_id)
    }

    fn record_seat(&mut self, index: usize, seat_id: &str) {
        let Some(id) = self.threads.get(index).map(|thread| thread.id.clone()) else {
            return;
        };
        if self.seat_records.get(seat_id) == Some(&id) {
            return;
        }
        self.seat_records.insert(seat_id.to_string(), id);
        self.persist_seat_record(seat_id);
    }

    /// このスレッドが持ち主の席の記録を消す（席から降りた・退いた）。
    pub(crate) fn forget_seat_record(&mut self, index: usize) {
        let Some(thread) = self.threads.get(index) else {
            return;
        };
        let seats: Vec<String> = self
            .seat_records
            .iter()
            .filter(|(_, id)| **id == thread.id)
            .map(|(seat, _)| seat.clone())
            .collect();
        for seat in seats {
            self.seat_records.remove(&seat);
            self.persist_seat_record(&seat);
        }
    }

    fn persist_seat_record(&self, seat_id: &str) {
        let Some(storage) = self.storage.as_ref() else {
            return;
        };
        let thread_id = self.seat_records.get(seat_id).map(String::as_str);
        if let Err(error) = storage.set_seat_thread(&self.seat_scope(), seat_id, thread_id) {
            eprintln!("席の持ち主を保存できない（再起動後に名前で探す）: {error:#}");
        }
    }

    /// 席の記録の作業場所（`threads.project` と同じ値）。
    fn seat_scope(&self) -> String {
        self.storage_scope
            .clone()
            .unwrap_or_else(|| self.dest_project.to_string())
    }

    /// DB を受け取った時: 記録を読み、DB より先に付いていた席はここで書く。
    pub(crate) fn restore_seat_records(&mut self) {
        let Some(storage) = self.storage.as_ref() else {
            return;
        };
        match storage.load_seat_threads(&self.seat_scope()) {
            Ok(records) => self.seat_records = records.into_iter().collect(),
            Err(error) => eprintln!("席の持ち主を読めない（名前で探す）: {error:#}"),
        }
        let seated: Vec<(usize, &'static str)> = self
            .threads
            .iter()
            .enumerate()
            .filter_map(|(index, thread)| Some((index, thread.seat.as_ref()?.id)))
            .collect();
        for (index, seat_id) in seated {
            self.record_seat(index, seat_id);
        }
    }

    /// セッションを立てる前に、予約された席を付ける（`start_session` から）。席の持ち主でなければ何もしない
    /// （同じ名前の別のスレッドへ席を移さない）。持ち主なのに付けられなければ
    /// `Err`（セッションを立てない）。
    pub(crate) fn claim_seat_before_session(
        &mut self,
        thread_index: usize,
        cx: &mut Context<Self>,
    ) -> Result<(), String> {
        let Some(thread) = self.threads.get(thread_index) else {
            return Ok(());
        };
        if thread.seat.is_some() || self.claimed_thread() != Some(thread_index) {
            return Ok(());
        }
        let Some(claim) = self.seat_claim.clone() else {
            return Ok(());
        };
        match (claim.resolve)(cx) {
            SeatResolution::Free => Ok(()),
            SeatResolution::Seat(policy) => {
                self.assign_seat(thread_index, policy, cx);
                Ok(())
            }
            SeatResolution::Unavailable(reason) => Err(reason),
        }
    }

    /// 席を外す（普通のスレッドに戻す）。前置きも外す。セッションは次の送信で立て直す。
    pub fn clear_seat(&mut self, index: usize, cx: &mut Context<Self>) {
        let Some(thread) = self.threads.get_mut(index) else {
            return;
        };
        if thread.seat.take().is_none() {
            return;
        }
        let id = thread.id.clone();
        self.prompt_context.remove(&id);
        self.forget_seat_record(index);
        cx.notify();
    }

    /// スレッドの席の決まり（席でなければ `None`）。
    pub fn thread_seat(&self, index: usize) -> Option<&SeatPolicy> {
        self.threads.get(index)?.seat.as_ref()
    }

    /// その名前の席に座っているスレッド。
    pub fn seat_thread(&self, seat_id: &str) -> Option<usize> {
        self.threads
            .iter()
            .position(|thread| thread.seat.as_ref().is_some_and(|seat| seat.id == seat_id))
    }

    /// 表示中のタブを変えずに、名前のスレッドを用意する（Captain の wake・知らせが表示を奪わない）。
    /// 見つからなければ新しく作る。空きタブの使い回しはしない（人間が開いた空のタブを取らない）。
    /// `aliases` は同じスレッドとみなす別名（表示言語を切り替えた後の前の言語の名前）。
    pub fn ensure_named_thread_quietly(
        &mut self,
        name: &str,
        aliases: &[String],
        agent: &str,
        cx: &mut Context<Self>,
    ) -> usize {
        if let Some(index) = self.threads.iter().position(|thread| {
            thread.name.as_ref() == name
                || aliases.iter().any(|alias| alias == thread.name.as_ref())
        }) {
            self.pin_thread_name(index);
            return index;
        }
        self.add_named_thread_quietly(name, agent, cx)
    }

    /// 表示中のタブを変えずに、名前を固定したスレッドを足す（同じ名前のスレッドが在っても使わない）。
    pub fn add_named_thread_quietly(
        &mut self,
        name: &str,
        agent: &str,
        cx: &mut Context<Self>,
    ) -> usize {
        let index = self.threads.len();
        let mut thread = Thread::empty(name.to_string(), index);
        apply_thread_defaults(&mut thread, cx);
        thread.agent = SharedString::from(agent.to_string());
        apply_agent_sticky(&mut thread, cx);
        self.threads.push(thread);
        self.pin_thread_name(index);
        cx.notify();
        index
    }

    /// 名前を固定していない会話のうち、`sources` のどれかから necoder の知らせ（[`Entry::AutoPrompt`]）を最後に
    /// 受けたもの。席も名前も失った席のスレッドを、知らせの履歴から見つけ直すために使う（Captain・FLEET-V2 §5.8）。
    /// 人が改名した会話・他の席の会話・別のエージェントの会話と、`excluded` が真を返す名前の会話は返さない。
    pub fn unpinned_thread_notified_by(
        &self,
        sources: &[String],
        agent: &str,
        excluded: impl Fn(&str) -> bool,
    ) -> Option<usize> {
        self.threads
            .iter()
            .enumerate()
            .filter(|(_, thread)| {
                !thread.name_is_custom
                    && thread.seat.is_none()
                    && thread.agent.as_ref() == agent
                    && !excluded(&thread.name)
            })
            .filter_map(|(index, thread)| {
                let last = thread.entries.iter().rev().find_map(|entry| match entry {
                    Entry::AutoPrompt(auto)
                        if sources.iter().any(|source| source == auto.source.as_ref()) =>
                    {
                        Some(auto.sent_at.clone())
                    }
                    _ => None,
                })?;
                Some((last, index))
            })
            .max()
            .map(|(_, index)| index)
    }

    /// スレッドが話すエージェントの表示名。
    pub fn thread_agent(&self, index: usize) -> Option<SharedString> {
        self.threads.get(index).map(|thread| thread.agent.clone())
    }

    /// スレッドのモデル（value_id・空 = エージェントの既定）。
    pub fn thread_model(&self, index: usize) -> Option<SharedString> {
        self.threads.get(index).map(|thread| thread.model.clone())
    }

    /// スレッドの名前（添字は `statuses()` と同じ並び）。
    pub fn thread_name(&self, index: usize) -> Option<SharedString> {
        self.threads.get(index).map(|thread| thread.name.clone())
    }

    /// スレッドの数。
    pub fn thread_count(&self) -> usize {
        self.threads.len()
    }

    /// スレッドの名前を付け直す（AI Review のレビュー担当の `AI Review（Codex）`・FLEET-V2 §4.5、会話名に変わって
    /// いた Captain を元の名前へ戻す時・§5.8）。手で付けた名前と同じ扱い（自動の名付けで上書きしない）で、保存もする。
    /// 席はそのまま（降りるのは人が改名した時だけ）。
    pub fn set_thread_name(&mut self, index: usize, name: &str, cx: &mut Context<Self>) {
        let Some(thread) = self.threads.get_mut(index) else {
            return;
        };
        if thread.name.as_ref() == name && thread.name_is_custom {
            return;
        }
        thread.name = SharedString::from(name.to_string());
        self.pin_thread_name(index);
        // メタだけ（ターンの途中に呼ばれても、生成中の途切れた本文を DB に書かない）。
        self.persist_thread_meta(index);
        self.sync_running_registry(cx);
        cx.notify();
    }

    /// スレッドが話すエージェントとモデルを決める（AI Review のレビュー担当・FLEET-V2 §4.5）。効くのは次に
    /// 立てるセッションから — 呼び手は先に [`Self::rotate_thread_session`] で会話を交代しておく。
    pub fn set_thread_agent_and_model(
        &mut self,
        index: usize,
        agent: &str,
        model: &str,
        cx: &mut Context<Self>,
    ) {
        let Some(thread) = self.threads.get_mut(index) else {
            return;
        };
        if thread.agent.as_ref() != agent {
            thread.agent = SharedString::from(agent.to_string());
            // エージェントが替われば、前のエージェントの思考量・選択肢の記憶は効かない。
            thread.effort = SharedString::default();
            thread.options.clear();
        }
        thread.model = SharedString::from(model.to_string());
        cx.notify();
    }

    /// 最後のターンでエージェントが書いた本文（最後の人の発話より後の `Agent` を順につなぐ）。無ければ `None`。
    pub fn last_agent_reply(&self, index: usize) -> Option<String> {
        let thread = self.threads.get(index)?;
        let start = thread
            .entries
            .iter()
            .rposition(|entry| matches!(entry, Entry::User(_) | Entry::AutoPrompt(_)))
            .map_or(0, |position| position + 1);
        let reply: Vec<&str> = thread.entries[start..]
            .iter()
            .filter_map(|entry| match entry {
                Entry::Agent(text) => Some(text.as_ref()),
                _ => None,
            })
            .collect();
        (!reply.is_empty()).then(|| reply.join("\n\n"))
    }

    /// エージェントのモデルの選択肢 `(value_id, 表示名)`（このパネルが受け取った広告の在庫から・まだ無いスレッド
    /// と同じ引き方）。在庫が無ければ空（necoder 独自の綴りを作らない）。
    pub fn model_choices_for_agent(
        &self,
        agent: &str,
        cx: &App,
    ) -> Vec<(SharedString, SharedString)> {
        self.fresh_model_choices(&SharedString::from(agent.to_string()), cx)
    }

    /// 席のスレッドを普通のスレッドとして退かせる（別の名前を付け、席と前置きを外す）。
    /// Captain のエージェントを替えた時、前の Captain の会話を残したまま新しい席を作るために使う。
    pub fn retire_seat_thread(&mut self, index: usize, name: String, cx: &mut Context<Self>) {
        let Some(thread) = self.threads.get_mut(index) else {
            return;
        };
        thread.name = SharedString::from(name);
        let unseated = thread.seat.take().is_some();
        let id = thread.id.clone();
        if unseated {
            self.prompt_context.remove(&id);
        }
        self.forget_seat_record(index);
        self.pin_thread_name(index);
        self.persist_thread(index);
        cx.notify();
    }

    /// スレッドの文脈の大きさ `(使っているトークン, 上限)`。会話の交代の判断に使う。
    pub fn thread_tokens(&self, index: usize) -> (u32, u32) {
        self.threads
            .get(index)
            .map(|thread| (thread.tokens_used, thread.tokens_max))
            .unwrap_or((0, 0))
    }

    /// 会話を交代する（FLEET-V2 §5.6）。送信路と会話 id を捨て、次の送信で `session/new` から始める。
    /// transcript には区切り（会話ではない 1 行・エージェントには送らない）を残す。実行中・承認待ち・
    /// 回答待ちなら何もしない（`false`）。
    pub fn rotate_thread_session(
        &mut self,
        index: usize,
        divider: String,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(thread) = self.threads.get_mut(index) else {
            return false;
        };
        if thread.running
            || thread.pending_permission.is_some()
            || thread.pending_elicitation.is_some()
        {
            return false;
        }
        thread.command_tx = None;
        // 自分で畳んだセッションの終了を「切れました」と報告させない（idle の弁と同じ作法）。
        thread.session_serial = 0;
        thread.acp_session_id = None;
        thread.session_seated = false;
        thread.session_used = false;
        thread.session_note = None;
        thread.seat_tools.clear();
        thread.tokens_used = 0;
        thread
            .entries
            .push(Entry::Notice(SharedString::from(divider)));
        let thread_id = thread.id.clone();
        // DB の会話 id も忘れる（再起動で古い会話を `session/load` しない）。
        if let Some(storage) = self.storage.clone() {
            cx.background_executor()
                .spawn(async move {
                    if let Err(error) = storage.clear_thread_session(&thread_id) {
                        eprintln!("会話の交代で古いセッション id を消せない: {error:#}");
                    }
                })
                .detach();
        }
        self.sync_running_registry(cx);
        cx.notify();
        true
    }

    /// セッションの作り方を席の決まりで上書きする（`start_session` から）。
    pub(crate) fn seat_session_preferences(
        &self,
        thread_index: usize,
        mut preferences: acp_client::SessionPreferences,
        cx: &App,
    ) -> acp_client::SessionPreferences {
        let Some(thread) = self.threads.get(thread_index) else {
            return preferences;
        };
        let Some(seat) = &thread.seat else {
            return preferences;
        };
        preferences.mode = seat_permission_mode(&thread.agent).map(str::to_string);
        // 他の MCP を持ち込ませない（Codex は自分の設定の MCP サーバも立ち上げる・Claude は `~/.claude` の
        // 設定と claude.ai のコネクタを持ち込む）。やり方の違いは acp_client に閉じ込めてある。
        let agent_id = acp_client::AgentKind::by_label(&thread.agent)
            .map(|kind| kind.id)
            .unwrap_or_default();
        // Codex のアカウントを設定で切り替えていれば（`agent_servers.codex.env.CODEX_HOME`）、止めるのはその
        // 置き場の設定のサーバ（そのセッションの codex-acp が読むのはそちら。necoder 自身の `~/.codex` ではない）。
        let codex_home = crate::agent_server_override("codex", cx)
            .and_then(|codex| codex.env.get("CODEX_HOME").map(std::path::PathBuf::from));
        acp_client::preset::restrict_mcp_to(
            &mut preferences,
            agent_id,
            seat.mcp_servers.clone(),
            &acp_client::mcp::codex_configured_server_names_for(codex_home.as_deref()),
        );
        if seat.read_only {
            acp_client::preset::forbid_writes(&mut preferences, agent_id);
        }
        preferences
    }

    /// 権限の問いの裁定（席のスレッドでなければ `None`＝従来どおり）。許可は**今回だけ**で答える
    /// （「常に許可」を返すとエージェント側が権限モードを切り替え、以後の問いが来なくなる）。
    ///
    /// 題名の無い要求（codex-acp の MCP の承認は id と印だけ）は、先に届いた同じ id の呼び出しの題名と種別で裁く。
    pub(crate) fn seat_permission(
        thread: &Thread,
        kind: Option<ToolCallKind>,
        title: &str,
        tool_call_id: &str,
        raw_input: Option<&str>,
        mcp_tool: bool,
    ) -> Option<chat::ChatPermission> {
        let seat = thread.seat.as_ref()?;
        let known = thread.seat_tools.get(tool_call_id);
        let title = match known {
            Some(call) if !call.title.is_empty() => format!("{title} {}", call.title),
            _ => title.to_string(),
        };
        let kind = kind.or_else(|| known.and_then(|call| call.kind));
        let command = shell_command_of(raw_input);
        Some(
            if seat_allows(seat, kind, &title, command.as_deref(), mcp_tool) {
                chat::ChatPermission::Allow
            } else {
                chat::ChatPermission::Deny {
                    notice: format!("{} {title}", seat.denied_notice),
                }
            },
        )
    }

    /// 見張り（道具の開始）: 席のスレッドで走り出した道具の種類と題名を控える。
    pub(crate) fn seat_note_tool_started(thread: &mut Thread, info: &acp_client::ToolCallInfo) {
        if thread.seat.is_none() {
            return;
        }
        let call = thread.seat_tools.entry(info.id.clone()).or_default();
        if info.kind.is_some() {
            call.kind = info.kind;
        }
        if let Some(title) = info.title.as_ref().filter(|title| !title.is_empty()) {
            call.title = title.clone();
        }
    }

    /// 見張り（道具の更新）: 編集・削除・移動が**成功して**終わったら決まりの漏れ。transcript に 1 行を積み、
    /// 道具のタイトルを返す（呼び手がターンを止めて workspace へ知らせる）。
    pub(crate) fn seat_check_tool_updated(
        thread: &mut Thread,
        info: &acp_client::ToolCallInfo,
    ) -> Option<String> {
        let seat = thread.seat.as_ref()?;
        let call = thread.seat_tools.entry(info.id.clone()).or_default();
        if info.kind.is_some() {
            call.kind = info.kind;
        }
        if let Some(title) = info.title.as_ref().filter(|title| !title.is_empty()) {
            call.title = title.clone();
        }
        if info.completed.is_none() {
            return None;
        }
        let kind = thread.seat_tools.remove(&info.id)?.kind?;
        if info.completed != Some(true) || !is_writing_tool(kind) {
            return None;
        }
        let title = info.title.clone().unwrap_or_else(|| format!("{kind:?}"));
        let notice = format!("{} {title}", seat.violation_notice);
        thread
            .entries
            .push(Entry::Agent(SharedString::from(notice)));
        Some(title)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn captain_seat() -> SeatPolicy {
        SeatPolicy {
            id: "captain",
            mcp_servers: Vec::new(),
            allowed_tools: vec!["fleet_propose_tasks".into(), "fleet_list_tasks".into()],
            denied_notice: "断った:".into(),
            violation_notice: "漏れた:".into(),
            read_only: false,
        }
    }

    #[test]
    fn a_seat_allows_reading_and_its_own_tools_and_refuses_writing_and_the_shell() {
        let seat = captain_seat();
        assert!(seat_allows(
            &seat,
            Some(ToolCallKind::Read),
            "Read src/main.rs",
            None,
            false
        ));
        assert!(seat_allows(
            &seat,
            Some(ToolCallKind::Search),
            "Grep TODO",
            None,
            false
        ));
        assert!(seat_allows(
            &seat,
            Some(ToolCallKind::Fetch),
            "WebFetch",
            None,
            false
        ));
        assert!(seat_allows(
            &seat,
            Some(ToolCallKind::Other),
            "mcp__necoder__fleet_propose_tasks",
            None,
            false
        ));
        assert!(
            seat_allows(&seat, None, "necoder.fleet_list_tasks", None, false),
            "エージェントごとの綴り違いも名前で拾う"
        );
        assert!(!seat_allows(
            &seat,
            Some(ToolCallKind::Edit),
            "Edit src/main.rs",
            None,
            false
        ));
        assert!(!seat_allows(
            &seat,
            Some(ToolCallKind::Delete),
            "rm",
            None,
            false
        ));
        assert!(!seat_allows(
            &seat,
            Some(ToolCallKind::Move),
            "mv",
            None,
            false
        ));
        assert!(
            !seat_allows(
                &seat,
                Some(ToolCallKind::Execute),
                "necoder fleet create . x",
                None,
                false
            ),
            "shell は道具の名前を含んでいても断る（CLI の抜け道）"
        );
        assert!(!seat_allows(
            &seat,
            Some(ToolCallKind::Other),
            "mcp__higgsfield__generate_image",
            None,
            false
        ));
        assert!(!seat_allows(&seat, None, "write_file", None, false));
        // codex-acp の MCP の承認は種別「実行」で来る。印があれば題名で決める（shell とは分ける）。
        assert!(seat_allows(
            &seat,
            Some(ToolCallKind::Execute),
            "mcp.necoder.fleet_propose_tasks",
            None,
            true
        ));
        assert!(!seat_allows(
            &seat,
            Some(ToolCallKind::Execute),
            "mcp.computer-use.click",
            None,
            true
        ));
        assert!(
            !seat_allows(
                &seat,
                Some(ToolCallKind::Execute),
                "fleet_list_tasks",
                None,
                false
            ),
            "印の無い実行は shell として断る"
        );
    }

    fn review_seat() -> SeatPolicy {
        SeatPolicy {
            id: "ai-review",
            read_only: true,
            allowed_tools: Vec::new(),
            ..captain_seat()
        }
    }

    fn shell_allowed(seat: &SeatPolicy, command: &str) -> bool {
        seat_allows(
            seat,
            Some(ToolCallKind::Execute),
            "Run command",
            Some(command),
            false,
        )
    }

    /// 読み取り専用の席（AI Review の Codex）は、読むだけの shell を通す。Codex はファイルを読むのにも
    /// shell を使うので、断ると渡された差分の外を読めない。
    #[test]
    fn a_read_only_seat_allows_shell_commands_that_only_read() {
        let seat = review_seat();
        for command in [
            "cat crates/agent_panel/src/seat.rs",
            "rg -n \"seat_allows\" crates",
            "rg --files | rg seat",
            "grep -rn TODO src 2>/dev/null",
            "ls -la crates",
            "sed -n '1,200p' src/main.rs",
            "sed -n -e '10,20p' -e '40,$p' src/main.rs",
            "nl -ba src/lib.rs | sed -n '30,80p'",
            "head -50 README.md && tail -n 20 README.md",
            "wc -l src/*.rs",
            "find crates -name '*.rs' -type f",
            "git diff main...HEAD -- crates/agent_panel",
            "git log --oneline -20",
            "git show HEAD:src/main.rs",
            "git --no-pager diff --stat 2>&1",
            "git -C /repo status --short",
            "git branch --show-current",
            "cd crates/agent_panel && rg -n 'fn seat_allows' src",
            "rg -n 'end$' src",
        ] {
            assert!(shell_allowed(&seat, command), "{command} は読むだけ");
        }
    }

    #[test]
    fn a_read_only_seat_refuses_shell_commands_that_write_or_cannot_be_judged() {
        let seat = review_seat();
        for command in [
            // 書く・消す・移す
            "rm -rf target",
            "mv a.rs b.rs",
            "cp a.rs b.rs",
            "touch new.rs",
            "mkdir out",
            "cat a.rs > b.rs",
            "echo hi >> notes.md",
            "rg foo &> out.txt",
            "git diff >&out.patch",
            "cat a.rs | tee b.rs",
            "sed -i 's/a/b/' src/main.rs",
            "sed -n 's/a/b/w out.txt' src/main.rs",
            "sed -n '1e rm -rf /' src/main.rs",
            "sed 's/a/b/' src/main.rs",
            "sort -o out.txt in.txt",
            "uniq in.txt out.txt",
            "find . -name '*.tmp' -delete",
            "find . -exec rm {} ;",
            "fd tmp -x rm",
            "rg --pre ./run.sh foo",
            "git commit -m wip",
            "git checkout main",
            "git branch -D old",
            "git reset --hard",
            "git -c core.pager=sh log",
            "git diff --output=out.patch",
            "git diff --ext-diff",
            // 判定できない
            "cat $(echo a.rs)",
            "cat `ls`",
            "cat \"$HOME/.ssh/id_rsa\"",
            "FOO=1 cat a.rs",
            "/bin/rm a.rs",
            "(cd src && ls)",
            "ls &",
            "cat < a.rs",
            "python3 -c 'print(1)'",
            "bash -c 'rm -rf /'",
            "xargs rm < list.txt",
            "cargo build",
            "cat 'unterminated",
            "",
            "   ",
        ] {
            assert!(!shell_allowed(&seat, command), "{command} は断る");
        }
    }

    /// shell を通すのは読み取り専用の席だけ。Captain の席は今までどおり shell を一律に断り、
    /// 実コマンドが分からない shell の承認も断る。
    #[test]
    fn only_a_read_only_seat_lets_reading_shell_commands_through() {
        assert!(!shell_allowed(&captain_seat(), "cat src/main.rs"));
        assert!(!seat_allows(
            &review_seat(),
            Some(ToolCallKind::Execute),
            "cat src/main.rs",
            None,
            false
        ));
        assert_eq!(
            shell_command_of(Some(r#"{"command":"git diff","cwd":"/repo"}"#)).as_deref(),
            Some("git diff")
        );
        assert_eq!(shell_command_of(Some(r#"{"command":["ls"]}"#)), None);
        assert_eq!(shell_command_of(None), None);
    }

    #[test]
    fn seat_modes_are_the_asking_modes_of_each_agent() {
        assert_eq!(seat_permission_mode("Claude Code"), Some("default"));
        assert_eq!(seat_permission_mode("Codex"), Some("read-only"));
        assert_eq!(seat_permission_mode("Qwen Code"), None);
        assert_eq!(seat_permission_mode("unknown"), None);
    }
}
