#!/usr/bin/env bash
# Linux で自分のユーザー領域へ入れる（sudo 不要・ドッグフーディング用）。
# ビルド → ~/.local/bin/necoder に配置 → .desktop とアイコンを ~/.local/share へ、までを 1 コマンドで。
#
# Dock（GNOME 等）にアイコンが出る条件は「窓の app_id（workspace::APP_ID）と同じ名前の
# .desktop があり、その Icon= のアイコンがテーマにある」こと。deb（bundle-deb.sh）は同じ物を
# /usr 配下へ入れる。両方入れると ~/.local 側が優先される。
#
# 使い方: ./scripts/install-linux.sh [release|debug]   （既定 release）
set -euo pipefail
cd "$(dirname "$0")/.."

PROFILE="${1:-release}"
APP_ID="dev.necoder.editor"
BIN_DIR="$HOME/.local/bin"
DATA_DIR="${XDG_DATA_HOME:-$HOME/.local/share}"

if [ "$PROFILE" = "release" ]; then
    cargo build --release -p necoder --bin necoder
    TARGET_DIR="target/release"
else
    cargo build -p necoder --bin necoder
    TARGET_DIR="target/debug"
fi

# 動作中のバイナリへの上書きは ETXTBSY で失敗するので、隣に置いてから rename で差し替える。
mkdir -p "$BIN_DIR"
install -m 755 "$TARGET_DIR/necoder" "$BIN_DIR/.necoder.new"
mv -f "$BIN_DIR/.necoder.new" "$BIN_DIR/necoder"

python3 scripts/make-icon-linux.py crates/necoder/assets/icon/necoder.png target/linux-icons
mkdir -p "$DATA_DIR/icons"
cp -r target/linux-icons/hicolor "$DATA_DIR/icons/"

# Exec= は絶対パスにする（~/.local/bin が PATH に無いセッションでも Dock から起動できるように）。
mkdir -p "$DATA_DIR/applications"
sed "s|^Exec=necoder |Exec=$BIN_DIR/necoder |" "packaging/linux/$APP_ID.desktop" \
    > "$DATA_DIR/applications/$APP_ID.desktop"

# キャッシュ更新は無くても次回ログインで拾われるので、道具が無ければ黙って飛ばす。
if command -v gtk-update-icon-cache >/dev/null 2>&1; then
    gtk-update-icon-cache -f -t "$DATA_DIR/icons/hicolor" >/dev/null 2>&1 || true
fi
if command -v update-desktop-database >/dev/null 2>&1; then
    update-desktop-database "$DATA_DIR/applications" >/dev/null 2>&1 || true
fi

echo "インストール完了: $BIN_DIR/necoder"
echo "→ アクティビティ（アプリ一覧）から necoder を起動すると Dock にアイコンが出る（右クリックでピン留め可）"
case ":$PATH:" in
    *":$BIN_DIR:"*) ;;
    *) echo "→ 端末から necoder と打つには $BIN_DIR を PATH に足す" ;;
esac
