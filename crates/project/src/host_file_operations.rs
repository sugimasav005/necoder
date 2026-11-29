//! エクスプローラのファイル操作を、手元と接続先（SSH）のどちらでも行う。
//!
//! 手元は従来の `*_local`（std::fs・OS のゴミ箱）へそのまま渡す。接続先は daemon に新しい request を
//! 足さず、[`Host`] の `metadata` / `write_file` / `run_command`（`mkdir` / `mv` / `cp` / `sh`）で組む
//! （接続先は常に POSIX の Linux）。どれも blocking なので、呼び出し側は背景で回す。
//!
//! - **上書きしない**: 作る先・移す先に同じ名前があれば断る（手元と同じ）。
//! - **接続先はゴミ箱に入れず完全に削除する**（[`delete_permanently_on`]）: 接続先のゴミ箱は necoder
//!   から見えず戻す画面も無いので、溜まってディスクを食うだけになる（`$HOME` と別のマウントなら
//!   丸ごとコピーにもなる）。代わりに呼び出し側で名前を出して確かめてから消す（UI-SPEC §エクスプローラ）。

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

/// 完全に削除する（ゴミ箱に入れない・取り消せない）。フォルダは中身ごと。シンボリックリンクは
/// リンクだけを消す（`rm -rf` は辿らない）。手元は使わない（手元は OS のゴミ箱・[`crate::move_to_trash_local`]）。
pub fn delete_permanently_on(host: &dyn Host, path: &Path) -> Result<()> {
    ensure!(
        host.is_remote(),
        "手元のファイルは完全には削除しない（ゴミ箱へ入れる）: {}",
        path.display()
    );
    let target = deletable_remote_path(path)?;
    ensure!(exists_on(host, path), "存在しない: {}", path.display());
    run_on(
        host,
        parent_of(path)?,
        "rm",
        vec!["-rf".into(), "--".into(), target],
    )?;
    ensure!(!exists_on(host, path), "削除できない: {}", path.display());
    Ok(())
}

/// `rm -rf` に渡してよいパスか確かめ、接続先の書き方にする。絶対パスで、名前があり（`/` そのものや
/// `..` で終わる形でない）、`.` / `..` の段を含まないものだけ。
fn deletable_remote_path(path: &Path) -> Result<String> {
    let text = remote_text(path);
    let trimmed = text.trim_end_matches('/');
    let is_safe = trimmed.starts_with('/')
        && trimmed.len() > 1
        && trimmed
            .split('/')
            .skip(1)
            .all(|part| !part.is_empty() && part != "." && part != "..");
    ensure!(is_safe, "このパスは削除しない: {}", path.display());
    Ok(trimmed.to_string())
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
        // 接続先はゴミ箱に入れない（完全に削除する）ので、ここへは来ない。古い履歴でも戻さない。
        FileOperation::Trashed { original, .. } => Err(UndoError::TrashLocationUnknown {
            original: original.clone(),
        }),
    }
}

/// 作ったものを片付ける。空のファイル・空のフォルダは消す。中身があれば消さずに断る（接続先には
/// ゴミ箱を使わないので、作った後に書いた中身を取り消しで失わせない）。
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
        return Err(UndoError::NotEmpty {
            path: path.to_path_buf(),
        });
    };
    removed.map_err(|error| UndoError::Io(error.context(format!("片付けに失敗: {}", path.display()))))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_named_absolute_paths_are_deleted() {
        assert_eq!(
            deletable_remote_path(Path::new("/home/me/project/old dir/")).ok(),
            Some("/home/me/project/old dir".to_string())
        );
        for refused in [
            "/",
            "//",
            "relative/a.txt",
            "/home/me/..",
            "/home/./me",
            "/home//me",
            "",
        ] {
            assert!(
                deletable_remote_path(Path::new(refused)).is_err(),
                "{refused:?} を消そうとした"
            );
        }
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
