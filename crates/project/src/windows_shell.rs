//! Windows のシェル操作（ごみ箱へ入れる・エクスプローラーで表示・既定のアプリで開く）。
//!
//! macOS 版（`/usr/bin/trash`・`open -R`・`open`）と同じ意図の関数を Win32 API で組む
//! （WINDOWS-PORT.md「意図の名前で関数を切って中で分岐する」）。呼び出し側は
//! [`crate::move_to_trash_local`] / [`crate::reveal_in_finder_local`] /
//! [`crate::open_with_default_app_local`] のまま。
//!
//! **UI スレッドでシェルの API を直接呼ばない**: `ShellExecuteW` や `SHFileOperationW` は処理の途中で
//! そのスレッドのメッセージを回す。GPUI のマウスの処理の中（＝ GPUI の状態を借りている最中）から
//! 呼ぶと、necoder の窓の処理が再入して `RefCell already borrowed` で落ちる（ファイルツリーの
//! ダブルクリック = 既定のアプリで開く・2026-11-28）。開く・表示は別プロセス（`explorer.exe`）に頼み、
//! ゴミ箱は専用のスレッドで回してその終わりを待つ。

use anyhow::{ensure, Context as _, Result};
use std::os::windows::ffi::OsStrExt as _;
use std::os::windows::process::CommandExt as _;
use std::path::{Path, PathBuf};
use windows_sys::Win32::UI::Shell::{
    SHFileOperationW, FOF_ALLOWUNDO, FOF_NOCONFIRMATION, FOF_NOERRORUI, FOF_SILENT,
    FOF_WANTNUKEWARNING, FO_DELETE, SHFILEOPSTRUCTW,
};

/// シェルへ渡す形のパス（絶対パス・区切りは `\`）。`\\?\` は付けない（シェルの API が受け付けない）。
fn shell_path(path: &Path) -> Result<PathBuf> {
    let absolute = std::path::absolute(path)
        .with_context(|| format!("絶対パスにできない: {}", path.display()))?;
    Ok(PathBuf::from(
        absolute.to_string_lossy().replace('/', "\\"),
    ))
}

/// UTF-16 の終端付き文字列（`extra_nul` = 末尾に足す 0 の数）。
fn wide(path: &Path, extra_nul: usize) -> Vec<u16> {
    let mut wide: Vec<u16> = path.as_os_str().encode_wide().collect();
    wide.extend(std::iter::repeat_n(0, extra_nul));
    wide
}

/// ごみ箱へ入れる。ごみ箱が使えない場所（ネットワークドライブ・大きすぎる）では、黙って完全削除せず
/// Windows の確認（「完全に削除しますか」）を出す（`FOF_WANTNUKEWARNING`）。断られたら失敗を返す。
/// ごみ箱の中の場所は分からないので、取り消し（⌘Z）では戻せない（エクスプローラーのごみ箱から戻す）。
pub(crate) fn move_to_recycle_bin(path: &Path) -> Result<()> {
    let target = shell_path(path)?;
    // pFrom は「0 区切りの一覧・最後は 0 が 2 つ」。1 件なので終端の 0 を 2 つ足す。
    let from = wide(&target, 2);
    // 専用のスレッドで回す（SHFileOperationW は確認の窓などでメッセージを回す＝UI スレッドで呼ぶと
    // necoder の窓の処理が再入する）。呼んだ側はこのスレッドの終わりを待つだけで、メッセージは回さない。
    let (code, aborted) = std::thread::Builder::new()
        .name("necoder-recycle-bin".to_string())
        .spawn(move || delete_to_recycle_bin(&from))
        .context("ごみ箱へ入れるスレッドを起こせない")?
        .join()
        .map_err(|_panic| anyhow::anyhow!("ごみ箱へ入れるスレッドが落ちた: {}", path.display()))?;
    ensure!(
        code == 0,
        "ごみ箱へ入れられない（SHFileOperation のコード {code:#x}）: {}",
        path.display()
    );
    ensure!(!aborted, "ごみ箱へ入れるのを取りやめた: {}", path.display());
    ensure!(
        path.symlink_metadata().is_err(),
        "ごみ箱へ入れた後も残っている: {}",
        path.display()
    );
    Ok(())
}

/// `SHFileOperationW` の FO_DELETE（ごみ箱へ）。戻り値は（コード, 取りやめたか）。
/// `from` は二重の 0 で終わる UTF-16。[`move_to_recycle_bin`] の専用スレッドの中で呼ぶ。
fn delete_to_recycle_bin(from: &[u16]) -> (i32, bool) {
    let flags =
        FOF_ALLOWUNDO | FOF_NOCONFIRMATION | FOF_SILENT | FOF_NOERRORUI | FOF_WANTNUKEWARNING;
    let mut operation = SHFILEOPSTRUCTW {
        hwnd: std::ptr::null_mut(),
        wFunc: FO_DELETE,
        pFrom: from.as_ptr(),
        pTo: std::ptr::null(),
        // 構造体の欄は u16（旗の定義は u32）。使う旗はどれも u16 に収まる。
        fFlags: flags as u16,
        fAnyOperationsAborted: 0,
        hNameMappings: std::ptr::null_mut(),
        lpszProgressTitle: std::ptr::null(),
    };
    // SAFETY: `operation` と `from`（二重の 0 で終わる UTF-16）はこの呼び出しの間ずっと生きている。
    let code = unsafe { SHFileOperationW(&mut operation) };
    (code, operation.fAnyOperationsAborted != 0)
}

/// エクスプローラーで親フォルダを開き、`path` を選んだ状態にする（`explorer.exe /select,"…"`）。
/// explorer.exe は成功しても終了コード 1 を返すことがあるので、起動できたかだけを見る。
pub(crate) fn reveal_in_explorer(path: &Path) -> Result<()> {
    ensure!(path.exists(), "存在しない: {}", path.display());
    let target = shell_path(path)?;
    // `/select,` と引用符付きのパスを 1 つの引数として渡す（Rust の既定の引用だと
    // `"/select,C:\a b"` になり、空白を含むパスで選択されない）。Windows のパスに `"` は入らない。
    child_process::command("explorer.exe")
        .raw_arg(format!("/select,\"{}\"", target.display()))
        .spawn()
        .context("explorer.exe の起動に失敗")?;
    Ok(())
}

/// 既定のアプリで開く（ファイル = 関連付けのアプリ・フォルダ = エクスプローラー）。`explorer.exe "<path>"`
/// に頼む（エクスプローラーでダブルクリックしたのと同じ。関連付けが無ければ Windows が「このファイルを開く
/// 方法」を訊く）。`ShellExecuteW` は UI スレッドでメッセージを回して necoder を落としたので使わない
/// （モジュールの説明）。explorer.exe の終了コードは成功でも 1 なので、起動できたかだけを見る。
pub(crate) fn open_with_default_app(path: &Path) -> Result<()> {
    ensure!(path.exists(), "存在しない: {}", path.display());
    let target = shell_path(path)?;
    child_process::command("explorer.exe")
        .raw_arg(format!("\"{}\"", target.display()))
        .spawn()
        .context("explorer.exe の起動に失敗")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let directory =
            std::env::temp_dir().join(format!("necoder_windows_shell_{name}_{}", std::process::id()));
        let _removed = std::fs::remove_dir_all(&directory);
        std::fs::create_dir_all(&directory).unwrap();
        directory
    }

    #[test]
    fn shell_paths_are_absolute_with_backslashes() {
        let path = shell_path(Path::new("C:/Users/me/My Project/notes.txt")).unwrap();
        assert_eq!(path, PathBuf::from(r"C:\Users\me\My Project\notes.txt"));
        let relative = shell_path(Path::new("notes.txt")).unwrap();
        assert!(relative.is_absolute(), "{}", relative.display());
    }

    /// 本物のごみ箱へ入れる（一時フォルダの中の、この試験で作ったファイルとフォルダだけ）。
    /// 走らせるたびに使う人のごみ箱へ 2 件たまるので、普段の `cargo test` では回さない
    /// （`cargo test -p project -- --ignored recycle_bin` で手で回す）。
    #[test]
    #[ignore = "使う人のごみ箱に項目が残る"]
    fn files_and_folders_go_to_the_recycle_bin() {
        let directory = scratch("trash");
        let file = directory.join("消す メモ.txt");
        std::fs::write(&file, "x").unwrap();
        move_to_recycle_bin(&file).unwrap();
        assert!(!file.exists(), "ファイルが消える");

        let folder = directory.join("folder with space");
        std::fs::create_dir_all(folder.join("inner")).unwrap();
        std::fs::write(folder.join("inner/a.txt"), "a").unwrap();
        move_to_recycle_bin(&folder).unwrap();
        assert!(!folder.exists(), "フォルダごと消える");

        let missing = move_to_recycle_bin(&directory.join("無い.txt"));
        assert!(missing.is_err(), "無いものは失敗を返す");
        let _removed = std::fs::remove_dir_all(&directory);
    }
}
