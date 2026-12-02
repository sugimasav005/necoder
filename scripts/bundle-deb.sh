#!/usr/bin/env bash
# Debian / Ubuntu 向けの .deb を作る（cargo-deb）。
# 中身: /usr/bin/necoder・/usr/share/applications/dev.necoder.editor.desktop・hicolor アイコン各サイズ。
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

# cargo-deb 自身にビルドさせる（release プロファイル・strip 込み）。
cargo deb -p necoder

ls -1 target/debian/*.deb
