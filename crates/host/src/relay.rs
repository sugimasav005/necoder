//! stdio の中継（`docs/REMOTE-CHANNEL.md` §2.1）。接続先のプロセス（remote のエージェントが起こす MCP サーバ）の
//! stdio を、通り道のストリームで**手元のコマンド**の stdio へ繋ぐ。
//!
//! ```text
//! 接続先: エージェント ─stdio─ necoder-remote-server relay ─Unix socket─ daemon の中継口
//!                                                                         │ Event RelayOpen { token }
//! 手元:   necoder mcp --captain … ─stdio─ client（token → コマンド）◀─────┘ OpenRelay → ストリーム
//! ```
//!
//! - 手元が先に `token → コマンド` を登録し（[`RelayTargets::register`]）、接続先で起こすコマンド
//!   （[`StdioRelay`]）をエージェントへ渡す。接続先が何を名乗っても、手元が起こすのは登録したコマンドだけ
//! - 中継口は session の置き場（owner-only の 0700）にある 0600 の Unix socket（`ne` の口と同じ扱い）
//! - ストリームはプロセスと同じ扱い（欠けを許さない・切れても daemon が控えを持ち、繋ぎ直したら続く）

#[cfg(unix)]
use crate::server_stream::ServerStreams;
use crate::stream::{StreamHub, StreamKind, TcpStreamHandle};
use crate::{Request, Response};
use anyhow::{bail, Context as _, Result};
use std::collections::HashMap;
use std::io::{Read, Write};
#[cfg(unix)]
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::thread;

pub(crate) use crate::RelayEndpoint;

/// 接続先で起こすと、その stdio が手元のコマンドの stdio に繋がるコマンド（[`crate::Host::relay_to_local`]）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StdioRelay {
    /// 接続先の `necoder-remote-server` の絶対パス。
    pub program: String,
    pub args: Vec<String>,
}

/// 手元のコマンド（中継の先）。
#[derive(Debug, Clone, PartialEq, Eq)]
struct LocalCommand {
    program: String,
    args: Vec<String>,
}

/// 手元側: 中継口の場所（Hello で知る）と、token ごとの手元のコマンド。接続を張り直しても生き続ける
/// （[`crate::EventSink`] が持つ）。
#[derive(Default)]
pub(crate) struct RelayTargets {
    endpoint: Mutex<Option<RelayEndpoint>>,
    commands: Mutex<HashMap<String, LocalCommand>>,
}

impl RelayTargets {
    /// Hello の答えを覚える（中継口を持たない古い daemon なら消す）。
    pub(crate) fn set_endpoint(&self, endpoint: Option<RelayEndpoint>) {
        if let Ok(mut slot) = self.endpoint.lock() {
            *slot = endpoint;
        }
    }

    /// 手元のコマンドを登録し、接続先で起こすコマンドを返す。中継口を知らない（まだ繋がっていない・
    /// 古い daemon）なら `None`。同じコマンドは同じ token を使い回す（席を付け直すたびに増えない＝
    /// 渡す MCP の定義も変わらない）。**通信はしない**（UI スレッドから呼べる）。
    pub(crate) fn register(&self, program: &str, args: &[String]) -> Option<StdioRelay> {
        let endpoint = self.endpoint.lock().ok()?.clone()?;
        let command = LocalCommand {
            program: program.to_string(),
            args: args.to_vec(),
        };
        let mut commands = self.commands.lock().ok()?;
        let token = match commands
            .iter()
            .find(|(_, known)| **known == command)
            .map(|(token, _)| token.clone())
        {
            Some(token) => token,
            None => {
                let token = crate::ssh_link::random_session_id().ok()?;
                commands.insert(token.clone(), command);
                token
            }
        };
        Some(StdioRelay {
            program: endpoint.program,
            args: vec![
                "relay".to_string(),
                "--socket".to_string(),
                endpoint.socket,
                "--token".to_string(),
                token,
            ],
        })
    }

    fn command(&self, token: &str) -> Option<LocalCommand> {
        self.commands.lock().ok()?.get(token).cloned()
    }

    /// 接続先から中継の依頼が来た（[`crate::ServerEvent::RelayOpen`]）。reader スレッドから呼ぶので
    /// **ブロックしない**（別スレッドで手元のコマンドを起こして繋ぐ）。
    pub(crate) fn open(self: &Arc<Self>, streams: &Arc<StreamHub>, relay: u64, token: String) {
        let targets = self.clone();
        let streams = streams.clone();
        let spawned = thread::Builder::new()
            .name("necoder-relay".to_string())
            .spawn(move || {
                if let Err(error) = targets.serve(&streams, relay, &token) {
                    eprintln!("Remote SSH: 中継の 1 本が終わった: {error:#}");
                }
            });
        if let Err(error) = spawned {
            eprintln!("Remote SSH: 中継のスレッドを起動できない: {error}");
        }
    }

    fn serve(&self, streams: &Arc<StreamHub>, relay: u64, token: &str) -> Result<()> {
        let link = streams.current_link().context("接続先に繋がっていない")?;
        let refuse = |reason: String| -> Result<()> {
            link.request(&Request::RefuseRelay { relay, reason }, Vec::new())
                .map(|_| ())
        };
        let Some(command) = self.command(token) else {
            // GUI を開き直した後に、前の GUI が渡した定義でエージェントが繋いできた等。
            return refuse(
                "接続元の necoder はこの中継を知らない（necoder を開き直した後の古い設定）"
                    .to_string(),
            );
        };
        let spawned = child_process::command(&command.program)
            .args(&command.args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            // 手元のコマンドの知らせは GUI の stderr へ（MCP の本文は stdout だけ）。
            .stderr(Stdio::inherit())
            .spawn();
        let mut child = match spawned {
            Ok(child) => child,
            Err(error) => {
                return refuse(format!(
                    "接続元でコマンドを起こせない（{}）: {error}",
                    command.program
                ))
            }
        };
        let (Some(mut child_stdin), Some(mut child_stdout)) =
            (child.stdin.take(), child.stdout.take())
        else {
            stop_child(&mut child);
            return refuse("接続元のコマンドの stdio を取れない".to_string());
        };
        let stream = streams.register(StreamKind::Process);
        let opened = link.request(
            &Request::OpenRelay {
                relay,
                stream_id: stream.id(),
            },
            Vec::new(),
        );
        match opened {
            Ok((Response::Opened, _)) => stream.mark_ready(),
            Ok(_) | Err(_) => {
                stream.fail("接続先が中継を開けなかった");
                stop_child(&mut child);
                return match opened {
                    Err(error) => Err(error).context("接続先が中継を開けなかった"),
                    Ok(_) => bail!("接続先が中継を開けなかった（不正な応答）"),
                };
            }
        }
        let handle = TcpStreamHandle::new(stream);
        let mut upstream = handle.writer();
        let uploader = thread::Builder::new()
            .name("necoder-relay-up".to_string())
            .spawn(move || {
                // 手元のコマンドの stdout → 接続先のプロセスの stdin。drop(upstream) で接続先へ EOF が届く。
                let _copied = std::io::copy(&mut child_stdout, &mut upstream);
            })?;
        let mut downstream = handle.reader();
        let mut buffer = vec![0u8; 32 * 1024];
        loop {
            // 接続先のプロセスの stdout → 手元のコマンドの stdin。MCP は 1 行ずつ往復するので毎回 flush。
            let read = match downstream.read(&mut buffer) {
                Ok(0) | Err(_) => break,
                Ok(read) => read,
            };
            if child_stdin.write_all(&buffer[..read]).is_err() || child_stdin.flush().is_err() {
                break;
            }
        }
        // 接続先が閉じた（エージェントが MCP を止めた）か、ストリームを見失った。stdin を閉じれば
        // 手元のコマンドは終わる（`necoder mcp` は EOF で抜ける）。終わらなければ止める。
        drop(child_stdin);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while child.try_wait().ok().flatten().is_none() {
            if std::time::Instant::now() >= deadline {
                stop_child(&mut child);
                break;
            }
            thread::sleep(std::time::Duration::from_millis(50));
        }
        if uploader.join().is_err() {
            eprintln!("Remote SSH: 中継の上りのスレッドが落ちた");
        }
        drop(handle);
        Ok(())
    }
}

fn stop_child(child: &mut std::process::Child) {
    let _killed = child.kill();
    let _reaped = child.wait();
}

/// 接続先側: daemon の中継口（`<session>.relay` の Unix socket）。
#[cfg(unix)]
pub(crate) struct RelayGate {
    socket: PathBuf,
}

#[cfg(unix)]
impl RelayGate {
    pub(crate) fn start(session_socket: &Path, streams: &Arc<ServerStreams>) -> Result<Self> {
        use std::os::unix::fs::PermissionsExt as _;
        use std::os::unix::net::UnixListener;

        let socket = session_socket.with_extension("relay");
        if socket.exists() {
            let _stale = std::fs::remove_file(&socket);
        }
        let listener = UnixListener::bind(&socket)
            .with_context(|| format!("中継口を bind できない: {}", socket.display()))?;
        std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0o600))?;
        let streams = streams.clone();
        thread::Builder::new()
            .name("necoder-relay-gate".to_string())
            .spawn(move || {
                for connection in listener.incoming() {
                    let Ok(connection) = connection else {
                        break;
                    };
                    let streams = streams.clone();
                    let spawned = thread::Builder::new()
                        .name("necoder-relay-accept".to_string())
                        .spawn(move || {
                            if let Err(error) = streams.accept_relay(connection) {
                                eprintln!("necoder-remote-server: 中継に答えられない: {error:#}");
                            }
                        });
                    if let Err(error) = spawned {
                        eprintln!("necoder-remote-server: 中継のスレッドを起動できない: {error}");
                    }
                }
            })
            .context("中継口のスレッドを起動できない")?;
        Ok(Self { socket })
    }

    /// Hello で client へ教える中継口（この実行ファイルと socket）。
    pub(crate) fn endpoint(&self) -> Result<RelayEndpoint> {
        let program = std::env::current_exe().context("remote server の実体が分からない")?;
        Ok(RelayEndpoint {
            program: program.display().to_string(),
            socket: self.socket.display().to_string(),
        })
    }
}

#[cfg(unix)]
impl Drop for RelayGate {
    fn drop(&mut self) {
        let _socket = std::fs::remove_file(&self.socket);
    }
}

/// 接続先で起こす中継（`necoder-remote-server relay --socket <path> --token <token>`）。stdin を中継口へ、
/// 中継口からの中身を stdout へ流す。断られたら理由を stderr に書いて 1 で終わる。
#[cfg(unix)]
pub(crate) fn run_relay(args: &[String]) -> Result<()> {
    use std::os::unix::net::UnixStream;

    let mut socket = None;
    let mut token = None;
    let mut rest = args.iter();
    while let Some(argument) = rest.next() {
        match argument.as_str() {
            "--socket" => socket = rest.next().cloned(),
            "--token" => token = rest.next().cloned(),
            other => bail!("relay: 知らない引数: {other}"),
        }
    }
    let (Some(socket), Some(token)) = (socket, token) else {
        bail!("使い方: necoder-remote-server relay --socket PATH --token TOKEN");
    };
    let mut stream = UnixStream::connect(&socket).with_context(|| {
        format!("中継口に繋げない（{socket}）。necoder の Remote SSH の接続が切れて daemon が終わった可能性")
    })?;
    writeln!(stream, "{}", serde_json::json!({ "token": token }))?;
    stream.flush()?;
    let answer = crate::server_stream::read_line_unbuffered(&mut stream, 4096)
        .context("中継口から答えが無い")?;
    let answer: serde_json::Value =
        serde_json::from_str(&answer).context("中継口の答えが JSON ではない")?;
    if answer.get("ok").and_then(serde_json::Value::as_bool) != Some(true) {
        bail!(
            "中継を断られた: {}",
            answer
                .get("error")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("理由不明")
        );
    }
    let mut upstream = stream.try_clone()?;
    thread::Builder::new()
        .name("necoder-relay-stdin".to_string())
        .spawn(move || {
            let mut stdin = std::io::stdin().lock();
            let _copied = std::io::copy(&mut stdin, &mut upstream);
            let _closed = upstream.shutdown(std::net::Shutdown::Write);
        })?;
    let mut stdout = std::io::stdout().lock();
    let mut buffer = vec![0u8; 32 * 1024];
    loop {
        let read = match stream.read(&mut buffer) {
            Ok(0) => break,
            Ok(read) => read,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error.into()),
        };
        stdout.write_all(&buffer[..read])?;
        stdout.flush()?;
    }
    Ok(())
}

#[cfg(not(unix))]
pub(crate) fn run_relay(_args: &[String]) -> Result<()> {
    bail!("中継は Unix の接続先でのみ使えます")
}
