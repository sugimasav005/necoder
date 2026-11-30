//! remote-server の版の文字列（`SERVER_VERSION`）を組み立てる。
//!
//! 既定はパッケージの版そのもの（`0.1.41`）。環境変数 `NECODER_BUILD_TAG` があれば
//! `0.1.41-<tag>` にする。手元で直したビルド（fork の自分用ブランチ等）は、パッケージの版が
//! 同じでも接続先のサーバと中身が違う。版の照合は文字列の一致だけなので、タグを変えないと
//! 接続先に残った古いサーバ（と、再接続に備えて残る daemon）がそのまま使われ続ける。
//! タグを付けると置き場（`servers/<版>-p<n>/`）も daemon のソケットも別になり、次の接続で
//! 新しいサーバが送られる。`.cargo/config.toml` の `[env]` に書けば、本体と remote-server の
//! 両方のビルドに同じ値が入る（版がずれない）。

fn main() {
    println!("cargo:rerun-if-env-changed=NECODER_BUILD_TAG");
    let package_version = std::env::var("CARGO_PKG_VERSION").unwrap_or_default();
    let tag = std::env::var("NECODER_BUILD_TAG").unwrap_or_default();
    let tag = tag.trim();
    let version = if tag.is_empty() {
        package_version
    } else {
        // 版は接続先のパス・ソケット名・`/bin/sh -c '…'` の中に入る。英数字と `.` `_` だけに絞る
        // （`-` は版との区切りに使うので、タグの中では使わない）。
        if !tag
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || matches!(character, '.' | '_'))
        {
            panic!(
                "NECODER_BUILD_TAG に使えるのは英数字と . _ だけです（{tag:?}）"
            );
        }
        format!("{package_version}-{tag}")
    };
    println!("cargo:rustc-env=NECODER_SERVER_VERSION={version}");
}
