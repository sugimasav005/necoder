#!/usr/bin/env bash
# Debian / Ubuntu 向けの .deb を作る（cargo-deb）。
# 中身: /usr/lib/necoder/{necoder,necoder-remote-server,remote/<triple>/}（/usr/bin/necoder は symlink）・/usr/share/applications/dev.necoder.editor.desktop・hicolor アイコン各サイズ。
# 設定の正は crates/necoder/Cargo.toml の [package.metadata.deb]。依存ライブラリは
# dpkg-shlibdeps が自動で拾う（$auto）。
#
# 使い方: ./scripts/bundle-deb.sh
#   → target/debian/necoder_<version>-1_<arch>.deb
#   入れる: sudo apt install ./target/debian/necoder_*.deb
set -euo pipefail
cd "$(dirname "$0")/.."

if ! cargo deb --version >/dev/null 2>&1; then
    echo "cargo-deb が無い → cargo install cargo-deb --locked" >&2
    exit 1
fi

# アイコンは中間物（target/ 配下）。Cargo.toml の assets はこのパスを指す。
python3 scripts/make-icon-linux.py crates/necoder/assets/icon/necoder.png target/linux-icons

# remote SSH サーバーを同梱する（bundle-mac.sh / bundle-windows.ps1 と同じ役割）。release では
# ssh_link.rs の dev fallback（target/debug）が効かないので、同梱しないと Remote SSH で繋げない。
# 置き場は /usr/lib/necoder/（本体の実体の隣）。Cargo.toml の assets が target/linux-deb/lib/ を丸ごと拾う。
#  - 同 OS 用: 本体の隣 `necoder-remote-server`（find_local_remote_server の sibling 探索先）
#  - Linux 接続先用: `remote/<triple>/necoder-remote-server`（find_remote_server_for の同梱探索先。
#    triple 一致が sibling より先に引かれるので、x86_64 の接続先には glibc に依らない musl 版が渡る）
STAGE=target/linux-deb/lib
rm -rf "$STAGE"
mkdir -p "$STAGE"
cargo build --release -p host --bin necoder-remote-server
cp target/release/necoder-remote-server "$STAGE/necoder-remote-server"
# x86_64 musl は rustup の target があれば手元で建てる（純 Rust なので zig 不要）。
if rustup target list --installed 2>/dev/null | grep -qx x86_64-unknown-linux-musl; then
    cargo build --release -p host --bin necoder-remote-server --target x86_64-unknown-linux-musl
fi
for triple in x86_64-unknown-linux-musl aarch64-unknown-linux-musl; do
    artifact="target/$triple/release/necoder-remote-server"
    if [ -f "$artifact" ]; then
        mkdir -p "$STAGE/remote/$triple"
        cp "$artifact" "$STAGE/remote/$triple/necoder-remote-server"
        echo "  remote server 同梱: $triple"
    elif [ "${NECODER_REQUIRE_REMOTE_SERVERS:-0}" = "1" ]; then
        echo "error: Linux remote server が無い: $artifact" >&2
        exit 1
    else
        echo "warning: $artifact が無い → $triple の接続先へは配備できない（CI の musl artifact を置くか、x86_64 は rustup target add x86_64-unknown-linux-musl）" >&2
    fi
done
# cargo-deb は自分で建てた物しか strip しないので、同梱する server はここで落とす。
find "$STAGE" -type f -name necoder-remote-server -exec strip {} +

# cargo-deb 自身にビルドさせる（release プロファイル・strip 込み）。
cargo deb -p necoder

ls -1 target/debian/*.deb
