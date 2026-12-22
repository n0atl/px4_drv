#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-2.0-only
"""PX-S1UD の配布フォルダーと、DriverHost に組み込んだ firmware のライセンス文書を配置する。"""
from pathlib import Path
import argparse
import hashlib
import shutil

WINUSB = Path(__file__).resolve().parents[1]
# DriverHost に組み込む firmware が linux-firmware の isdbt_rio.inp と同じ内容であることを固定し、別の firmware を配布しない
FIRMWARE_SHA256 = "054520642d5d09cb7ab7d08dbd6fd9ba9365de56adf2e7d7d06927f9845ff818"


def stage(dist):
    firmware = WINUSB / "pkg/DriverHost_PX4/firmware/isdbt_rio.inp"
    if hashlib.sha256(firmware.read_bytes()).hexdigest() != FIRMWARE_SHA256:
        raise ValueError("PX-S1UD firmware hash mismatch")
    for bits, platform in ((32, "x86"), (64, "x64")):
        folder = dist / f"BonDriver_PX-S1UD_{bits}bit"
        folder.mkdir(parents=True, exist_ok=True)
        binaries = WINUSB / "build" / platform / "Release-static"
        for source, name in (
            (binaries / "BonDriver_PX4.dll", "BonDriver_PX-S1UD.dll"),
            (binaries / "DriverHost_PX4.exe", "DriverHost_PX4.exe"),
            (binaries / "WinSCard.dll", "WinSCard.dll"),
            (WINUSB / "pkg/BonDriver_PX4/BonDriver_PX-S1UD.ini", "BonDriver_PX-S1UD.ini"),
            (WINUSB / "pkg/BonDriver_PX4/BonDriver_PX4-T.ChSet.txt", "BonDriver_PX4-T.ChSet.txt"),
            # ISDB-C (実験的) は既定で無効だが、INI のコメントの手順で有効にしたときに使う ChSet も置く
            (WINUSB / "pkg/BonDriver_PX4/BonDriver_PX-S1UD-C.ChSet.txt", "BonDriver_PX-S1UD-C.ChSet.txt"),
            (WINUSB / "pkg/DriverHost_PX4/DriverHost_PX4.ini", "DriverHost_PX4.ini"),
            (WINUSB.parent / "LICENSE", "LICENSE"),
        ):
            shutil.copy2(source, folder / name)
    # firmware は DriverHost_PX4.exe に組み込み済みのため、配布フォルダーへファイルを置かない。
    # 組み込んだ firmware の著作権表示と再配布条件は、配布物の最上位と PX-S1UD のフォルダーに置く
    for folder in (dist, dist / "BonDriver_PX-S1UD_32bit", dist / "BonDriver_PX-S1UD_64bit"):
        licenses = folder / "licenses/siano"
        licenses.mkdir(parents=True, exist_ok=True)
        for source in (WINUSB / "pkg/licenses/siano").iterdir():
            shutil.copy2(source, licenses / source.name)

if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("--dist", type=Path, default=WINUSB / "dist")
    args = parser.parse_args()
    stage(args.dist.resolve())
    print("PASS: PX-S1UD packages, pinned embedded firmware and license notices")
