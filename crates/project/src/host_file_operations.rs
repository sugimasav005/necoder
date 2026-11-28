//! エクスプローラのファイル操作を、手元と接続先（SSH）のどちらでも行う。
//!
//! 手元は従来の `*_local`（std::fs・OS のゴミ箱）へそのまま渡す。接続先は daemon に新しい request を
//! 足さず、[`Host`] の `metadata` / `write_file` / `run_command`（`mkdir` / `mv` / `cp` / `sh`）で組む
//! （接続先は常に POSIX の Linux）。どれも blocking なので、呼び出し側は背景で回す。
//!
//! - **上書きしない**: 作る先・移す先に同じ名前があれば断る（手元と同じ）。
//! - **完全には消さない**: 接続先の「ゴミ箱」は freedesktop.org のゴミ箱
//!   （`${XDG_DATA_HOME:-~/.local/share}/Trash` の `files/` と `info/*.trashinfo`）。Linux の
//!   ファイルマネージャや `gio trash --list` からも見え、⌘Z で戻せる（中での場所を覚える）。

use crate::file_operations::{FileOperation, UndoError};
use anyhow::{bail, ensure, Context as _, Result};
use host::{CommandSpec, Host, WriteCondition};
use std::path::{Path, PathBuf};

/// 接続先へ渡すパスの文字列。接続先は常に `/` 区切りなので、Windows で組んだ `\` を直す。
fn remote_text(path: &Path) -> String {
    let text = path.to_string_lossy();
    if cfg!(windows) {
        text.replace('\\', "/")
    } else {
        text.into_owned()
    }
}

/// 接続先のパスを `/` で組む（`PathBuf::join` は Windows だと `\` でつなぐ）。
fn remote_join(parent: &Path, name: &str) -> PathBuf {
    let parent = remote_text(parent);
    PathBuf::from(format!("{}/{}", parent.trim_end_matches('/'), name))
}

fn exists_on(host: &dyn Host, path: &Path) -> bool {
    host.metadata(path).is_ok()
}

/// `cwd`（プロジェクトの中の既にあるフォルダ）でコマンドを走らせ、失敗なら stderr を理由にする。
fn run_on(host: &dyn Host, cwd: &Path, program: &str, arguments: Vec<String>) -> Result<String> {
    let output = host
        .run_command(&CommandSpec::new(program, cwd).args(arguments))
        .with_context(|| format!("{program} を走らせられない"))?;
    if !output.success() {
        bail!(
            "{program} が失敗: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

fn parent_of(path: &Path) -> Result<&Path> {
    path.parent()
        .with_context(|| format!("親フォルダが無い: {}", path.display()))
}

/// 空のファイルを作る（既にあれば断る）。
pub fn create_file_on(host: &dyn Host, path: &Path) -> Result<()> {
    if !host.is_remote() {
        return crate::create_file_local(path);
    }
    ensure!(!exists_on(host, path), "既に存在する: {}", path.display());
    host.write_file(path, b"", WriteCondition::NotExists)
        .map(|_revision| ())
        .with_context(|| format!("作成に失敗: {}", path.display()))
}

/// フォルダを作る（既にあれば断る）。
pub fn create_dir_on(host: &dyn Host, path: &Path) -> Result<()> {
    if !host.is_remote() {
        return crate::create_dir_local(path);
    }
    ensure!(!exists_on(host, path), "既に存在する: {}", path.display());
    run_on(
        host,
        parent_of(path)?,
        "mkdir",
        vec!["--".into(), remote_text(path)],
    )
    .map(|_printed| ())
}

/// 名前の変更・移動（移す先に同じ名前があれば断る）。
pub fn rename_on(host: &dyn Host, from: &Path, to: &Path) -> Result<()> {
    if !host.is_remote() {
        return crate::rename_local(from, to);
    }
    ensure!(!exists_on(host, to), "移動先が既に存在する: {}", to.display());
    // `-n` = 上書きしない（確かめた後に誰かが作っても消さない）。`-T` = 移す先をフォルダの中と読まない。
    run_on(
        host,
        parent_of(from)?,
        "mv",
        vec![
            "-n".into(),
            "-T".into(),
            "--".into(),
            remote_text(from),
            remote_text(to),
        ],
    )?;
    ensure!(
        exists_on(host, to) && !exists_on(host, from),
        "名前を変更できない（移す先に同じ名前がある）: {}",
        to.display()
    );
    Ok(())
}

/// 複製する（`name copy.ext`、ぶつかれば `name copy 2.ext`…・フォルダは中身ごと）。
pub fn duplicate_on(host: &dyn Host, path: &Path) -> Result<PathBuf> {
    if !host.is_remote() {
        return crate::duplicate_local(path);
    }
    let parent = parent_of(path)?;
    let mut target = None;
    for name in crate::duplicate_names(path) {
        let candidate = remote_join(parent, &name);
        if !exists_on(host, &candidate) {
            target = Some(candidate);
            break;
        }
    }
    let target = target.context("複製先の名前を決められない（copy が多すぎる）")?;
    run_on(
        host,
        parent,
        "cp",
        // `-n` は付けない（新しい coreutils が「動きが変わるかもしれない」と警告する）。複製先が無いことは
        // 上で確かめ、後で有ることを確かめる。
        vec![
            "-R".into(),
            "--".into(),
            remote_text(path),
            remote_text(&target),
        ],
    )?;
    ensure!(
        exists_on(host, &target),
        "複製に失敗: {}",
        path.display()
    );
    Ok(target)
}

/// 接続先のゴミ箱へ入れるスクリプト（引数: `$1` = 入れるもの・`$2` = `.trashinfo` に書く元の場所）。
/// 同じ名前がゴミ箱にあれば `名前.2`… にずらし、入れた先（ゴミ箱の中の場所）を 1 行で返す。
///
/// 1 行ずつ並べて改行でつなぐ（[`script`]・複数行の文字列リテラルにしない）。Windows で
/// `core.autocrlf` の作業ツリーからビルドすると、リテラルの改行が CRLF になり、接続先の sh が
/// `set -e` の後ろの CR で失敗する。
const TRASH_SCRIPT: &[&str] = &[
    "set -e",
    r#"t="${XDG_DATA_HOME:-$HOME/.local/share}/Trash""#,
    r#"mkdir -p "$t/files" "$t/info""#,
    r#"b=$(basename -- "$1")"#,
    r#"n="$b""#,
    "i=2",
    r#"while [ -e "$t/files/$n" ] || [ -e "$t/info/$n.trashinfo" ]; do n="$b.$i"; i=$((i+1)); done"#,
    r#"printf '[Trash Info]\nPath=%s\nDeletionDate=%s\n' "$2" "$(date +%Y-%m-%dT%H:%M:%S)" > "$t/info/$n.trashinfo""#,
    r#"mv -- "$1" "$t/files/$n" || { rm -f -- "$t/info/$n.trashinfo"; exit 1; }"#,
    r#"printf '%s\n' "$t/files/$n""#,
];

/// ゴミ箱から戻すスクリプト（`$1` = ゴミ箱の中の場所・`$2` = 戻す先）。終了コード 3 = ゴミ箱に無い・
/// 4 = 戻す先に同じ名前がある。戻せたら対の `.trashinfo` を消す。
const RESTORE_SCRIPT: &[&str] = &[
    r#"[ -e "$1" ] || exit 3"#,
    r#"mv -n -T -- "$1" "$2""#,
    r#"[ -e "$2" ] && [ ! -e "$1" ] || exit 4"#,
    r#"info="${1%/*}"; info="${info%/files}/info/${1##*/}.trashinfo""#,
    r#"rm -f -- "$info""#,
];

fn script(lines: &[&str]) -> String {
    let mut text = lines.join("\n");
    text.push('\n');
    text
}

/// `.trashinfo` の `Path=` の書き方（freedesktop.org の仕様どおり、英数字と `/-_.~` 以外は %XX）。
fn trash_info_path(path: &str) -> String {
    let mut encoded = String::with_capacity(path.len());
    for byte in path.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'/' | b'-' | b'_' | b'.' | b'~') {
            encoded.push(byte as char);
        } else {
            encoded.push_str(&format!("%{byte:02X}"));
        }
    }
    encoded
}

/// ゴミ箱へ入れる。ゴミ箱の中の場所を返す（⌘Z で戻すため）。手元は OS のゴミ箱
/// （[`crate::move_to_trash_local`]）・接続先は freedesktop.org のゴミ箱。
pub fn move_to_trash_on(host: &dyn Host, path: &Path) -> Result<Option<PathBuf>> {
    if !host.is_remote() {
        return crate::move_to_trash_local(path);
    }
    ensure!(exists_on(host, path), "存在しない: {}", path.display());
    let original = remote_text(path);
    let printed = run_on(
        host,
        parent_of(path)?,
        "sh",
        vec![
            "-c".into(),
            script(TRASH_SCRIPT),
            "sh".into(),
            original.clone(),
            trash_info_path(&original),
        ],
    )?;
    let location = printed.lines().last().unwrap_or("").trim();
    ensure!(!location.is_empty(), "ゴミ箱に入れられない: {}", path.display());
    Ok(Some(PathBuf::from(location)))
}

/// 取り消しの履歴の 1 手を、後ろから順に戻す（手元は [`crate::file_operations::undo_file_operations_local`]）。
pub fn undo_file_operations_on(
    host: &dyn Host,
    operations: &[FileOperation],
) -> Result<(), UndoError> {
    if !host.is_remote() {
        return crate::file_operations::undo_file_operations_local(operations);
    }
    for operation in operations.iter().rev() {
        undo_remote(host, operation)?;
    }
    Ok(())
}

fn undo_remote(host: &dyn Host, operation: &FileOperation) -> Result<(), UndoError> {
    match operation {
        FileOperation::Created { path } => remove_created_remote(host, path),
        FileOperation::Moved { from, to } => {
            if !exists_on(host, to) {
                return Err(UndoError::SourceMissing { path: to.clone() });
            }
            if exists_on(host, from) {
                return Err(UndoError::DestinationExists { path: from.clone() });
            }
            rename_on(host, to, from).map_err(UndoError::Io)
        }
        FileOperation::Trashed { original, trashed } => {
            let Some(location) = trashed else {
                return Err(UndoError::TrashLocationUnknown {
                    original: original.clone(),
                });
            };
            if exists_on(host, original) {
                return Err(UndoError::DestinationExists {
                    path: original.clone(),
                });
            }
            restore_from_trash_remote(host, location, original)
        }
    }
}

/// 作ったものを片付ける。空のファイル・空のフォルダは消し、中身があればゴミ箱へ（手元と同じ）。
fn remove_created_remote(host: &dyn Host, path: &Path) -> Result<(), UndoError> {
    let Ok(metadata) = host.metadata(path) else {
        return Err(UndoError::SourceMissing {
            path: path.to_path_buf(),
        });
    };
    let parent = parent_of(path).map_err(UndoError::Io)?;
    let removed = if !metadata.is_dir && metadata.len == 0 {
        run_on(host, parent, "rm", vec!["-f".into(), "--".into(), remote_text(path)]).map(|_| ())
    } else if metadata.is_dir && host.read_dir(path).is_ok_and(|entries| entries.is_empty()) {
        run_on(host, parent, "rmdir", vec!["--".into(), remote_text(path)]).map(|_| ())
    } else {
        move_to_trash_on(host, path).map(|_location| ())
    };
    removed.map_err(|error| UndoError::Io(error.context(format!("片付けに失敗: {}", path.display()))))
}

/// ゴミ箱から元の場所へ戻し、対の `.trashinfo` を消す。ゴミ箱はプロジェクトの外なので、有無は
/// `metadata` ではなくシェルで確かめる（daemon はプロジェクトの外のパスを引かない）。
fn restore_from_trash_remote(
    host: &dyn Host,
    location: &Path,
    original: &Path,
) -> Result<(), UndoError> {
    let location = remote_text(location);
    let parent = parent_of(original).map_err(UndoError::Io)?;
    let output = host
        .run_command(&CommandSpec::new("sh", parent).args([
            "-c".to_string(),
            script(RESTORE_SCRIPT),
            "sh".to_string(),
            location,
            remote_text(original),
        ]))
        .map_err(UndoError::Io)?;
    match output.status_code {
        Some(0) => Ok(()),
        Some(3) => Err(UndoError::MissingFromTrash {
            original: original.to_path_buf(),
        }),
        Some(4) => Err(UndoError::DestinationExists {
            path: original.to_path_buf(),
        }),
        _ => Err(UndoError::Io(anyhow::anyhow!(
            "ゴミ箱から戻せない: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 接続先へ送るスクリプトに CR が入らない（ソースの改行が CRLF でも・`script` が `\n` でつなぐ）。
    #[test]
    fn scripts_sent_to_the_host_have_no_carriage_returns() {
        for lines in [TRASH_SCRIPT, RESTORE_SCRIPT] {
            let text = script(lines);
            assert!(!text.contains('\r'), "{text:?}");
            assert!(text.ends_with('\n'));
            // 手で接続先に流して確かめる時に使う（`--nocapture`）。
            println!("#==SCRIPT\n{text}#==END");
        }
    }

    #[test]
    fn trash_info_paths_are_percent_encoded() {
        assert_eq!(
            trash_info_path("/home/me/My Project/a.txt"),
            "/home/me/My%20Project/a.txt"
        );
        assert_eq!(trash_info_path("/home/me/メモ"), "/home/me/%E3%83%A1%E3%83%A2");
    }

    #[test]
    fn remote_paths_use_forward_slashes() {
        assert_eq!(
            remote_join(Path::new("/home/me/project"), "new dir"),
            PathBuf::from("/home/me/project/new dir")
        );
        assert_eq!(
            remote_join(Path::new("/home/me/project/"), "a.txt"),
            PathBuf::from("/home/me/project/a.txt")
        );
    }
}
