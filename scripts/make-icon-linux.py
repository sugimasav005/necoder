#!/usr/bin/env python3
"""Linux（freedesktop hicolor テーマ）用のアプリアイコンを作る。

原画は make-icon.py が作った角丸済みの `crates/necoder/assets/icon/necoder.png`（1024 正方）。
各サイズへ BOX で縮小し（pixel art のドットを濁らせない・make-icon.py と同じ方針）、
`<out_dir>/hicolor/<N>x<N>/apps/dev.necoder.editor.png` に置く。中間物なのでコミットしない
（既定の出力先は target/ 配下）。install-linux.sh と bundle-deb.sh が使う。

使い方:
    python3 scripts/make-icon-linux.py [source.png] [out_dir]
既定: source=crates/necoder/assets/icon/necoder.png / out_dir=target/linux-icons
"""
import os
import sys

from PIL import Image

# workspace::APP_ID・.desktop の Icon= と揃える。
ICON_NAME = "dev.necoder.editor"
SIZES = [16, 24, 32, 48, 64, 128, 256, 512]


def main() -> None:
    source = sys.argv[1] if len(sys.argv) > 1 else "crates/necoder/assets/icon/necoder.png"
    out_dir = sys.argv[2] if len(sys.argv) > 2 else "target/linux-icons"
    master = Image.open(source).convert("RGBA")
    for size in SIZES:
        directory = os.path.join(out_dir, "hicolor", f"{size}x{size}", "apps")
        os.makedirs(directory, exist_ok=True)
        path = os.path.join(directory, f"{ICON_NAME}.png")
        master.resize((size, size), Image.BOX).save(path)
        print(f"生成: {path}")


if __name__ == "__main__":
    main()
