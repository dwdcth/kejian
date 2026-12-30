#!/usr/bin/env bash
# Linux-hosted macOS ARM64 release build & UDIF UDZO .dmg packager for 刻简 (kejian).
# Uses cargo-zigbuild + MacOSX14.5.sdk + Pillow (.icns from assets/appicon-1024.png) + xorriso + fsck.hfsplus + libdmg-hfsplus.
set -euo pipefail
export LC_ALL=C

APP_ONLY="${APP_ONLY:-0}"
for arg in "$@"; do
  case "$arg" in
    --app-only) APP_ONLY=1 ;;
    *) echo "Usage: $0 [--app-only]" >&2; exit 2 ;;
  esac
done

REPO_ROOT="$(cd "$(dirname -- "$0")/.." && pwd)"
SDK="${MACOS_SDK:-}"
DMG_BIN="${DMG_BIN:-$(command -v dmg || true)}"
AUDIT="${AUDIT_SCRIPT:-}"
VERSION="${VERSION:-0.1.0}"
OUT_DIR="${OUT_DIR:-$REPO_ROOT/dist}"
TARGET="aarch64-apple-darwin"
APP_NAME="kejian"
APP_ID="io.kejian.desktop"
VOL_NAME="kejian"
DISPLAY_NAME_ZH="刻简"
DISPLAY_NAME_ZH_HANT="刻簡"
DMG_PATH="$OUT_DIR/${APP_NAME}-${VERSION}-arm64.dmg"
APP_PATH="$OUT_DIR/${APP_NAME}.app"
SOURCE_ICON="$REPO_ROOT/assets/appicon-1024.png"

command -v python3 >/dev/null 2>&1 || { echo "Missing required tool: python3" >&2; exit 1; }
test -n "$SDK" && test -d "$SDK" || { echo "Missing macOS SDK. Set MACOS_SDK=/path/to/MacOSX14.5.sdk." >&2; exit 1; }
test -f "$SOURCE_ICON" || { echo "Missing icon source: $SOURCE_ICON" >&2; exit 1; }
if [[ "$APP_ONLY" != "1" ]]; then
  for req in xorriso 7z; do
    command -v "$req" >/dev/null 2>&1 || { echo "Missing required tool: $req" >&2; exit 1; }
  done
  test -x /sbin/fsck.hfsplus || { echo "Missing /sbin/fsck.hfsplus" >&2; exit 1; }
  test -n "$DMG_BIN" && test -x "$DMG_BIN" || { echo "Missing dmg tool. Set DMG_BIN=/path/to/dmg (from libdmg-hfsplus)." >&2; exit 1; }
fi

mkdir -p "$OUT_DIR"

echo "=== [1/3] Build $TARGET release binaries (kejian-ui, kejian-cli) ==="
unset RUSTUP_TOOLCHAIN
TARGET_DIR="$(
  cd "$REPO_ROOT" && \
  cargo metadata --no-deps --format-version 1 | python3 -c 'import json,sys; print(json.load(sys.stdin)["target_directory"])'
)"

(
  cd "$REPO_ROOT"
  SDKROOT="$SDK" \
  MACOSX_DEPLOYMENT_TARGET="13.0" \
  CARGO_TARGET_AARCH64_APPLE_DARWIN_RUSTFLAGS="-C link-arg=-F${SDK}/System/Library/Frameworks -C link-arg=-L${SDK}/usr/lib -C link-arg=-Wl,-dead_strip -C link-arg=-Wl,-dead_strip_dylibs" \
    nice -n 10 ionice -c 3 cargo zigbuild --release --config 'profile.release.strip="symbols"' \
      -j 4 --bin kejian-ui --bin kejian-cli --target "$TARGET"
)

UI_BIN="$TARGET_DIR/$TARGET/release/kejian-ui"
CLI_BIN="$TARGET_DIR/$TARGET/release/kejian-cli"
if [[ -n "$AUDIT" && -f "$AUDIT" ]]; then
  python3 "$AUDIT" macos "$UI_BIN" --arch arm64
  python3 "$AUDIT" macos "$CLI_BIN" --arch arm64
else
  echo "INFO: AUDIT_SCRIPT not set; skipping Mach-O pre-audit."
fi

WORK="$(mktemp -d /tmp/kejian-dmg-work.XXXXXX)"
cleanup() {
  rm -rf "$WORK"
}
trap cleanup EXIT

echo "=== [2/3] Build AppIcon.icns from assets/appicon-1024.png (方案四 · 青花素瓷) ==="
ICNS_PATH="$WORK/AppIcon.icns"
python3 - "$SOURCE_ICON" "$ICNS_PATH" <<'PY'
import sys
from PIL import Image

src_path, icns_out = sys.argv[1], sys.argv[2]
img = Image.open(src_path).convert("RGBA")
if img.size != (1024, 1024):
    img = img.resize((1024, 1024), Image.Resampling.LANCZOS)
sizes = [(16, 16), (32, 32), (64, 64), (128, 128), (256, 256), (512, 512), (1024, 1024)]
img.save(icns_out, format="ICNS", sizes=sizes)
print(f"ICNS OK: {icns_out}")
PY

if [[ "$APP_ONLY" == "1" ]]; then
  echo "=== [3/3] Stage & verify ${APP_NAME}.app ==="
else
  echo "=== [3/3] Stage ${APP_NAME}.app & build verified UDIF UDZO .dmg ==="
fi
python3 - "$UI_BIN" "$CLI_BIN" "$ICNS_PATH" "$VERSION" "$APP_NAME" "$APP_ID" \
  "$VOL_NAME" "$DISPLAY_NAME_ZH" "$DISPLAY_NAME_ZH_HANT" "$DMG_BIN" "$AUDIT" "$WORK" "$DMG_PATH" "$APP_PATH" "$APP_ONLY" <<'PY'
import glob, hashlib, os, shutil, stat, struct, subprocess, sys

(ui_src, cli_src, icns_src, ver, app_name, app_id,
 vol_name, display_name_zh, display_name_zh_hant, dmg_bin, audit_py, work, dmg_path, app_path, app_only) = sys.argv[1:]

def sha256(path):
    h = hashlib.sha256()
    with open(path, "rb") as f:
        for chunk in iter(lambda: f.read(1 << 20), b""):
            h.update(chunk)
    return h.hexdigest()

def run(cmd, check=True):
    res = subprocess.run(cmd, text=True, capture_output=True)
    if check and res.returncode != 0:
        print(res.stdout)
        print(res.stderr, file=sys.stderr)
        raise RuntimeError(f"Command failed ({res.returncode}): {cmd}")
    return res

info_plist = f"""<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
\t<key>CFBundleDevelopmentRegion</key>
\t<string>zh-Hans</string>
\t<key>CFBundleLocalizations</key>
\t<array>
\t\t<string>zh-Hans</string>
\t\t<string>zh_CN</string>
\t\t<string>zh-Hant</string>
\t\t<string>en</string>
\t\t<string>Base</string>
\t</array>
\t<key>LSHasLocalizedDisplayName</key>
\t<true/>
\t<key>CFBundleName</key>
\t<string>{app_name}</string>
\t<key>CFBundleDisplayName</key>
\t<string>{app_name}</string>
\t<key>CFBundleIdentifier</key>
\t<string>{app_id}</string>
\t<key>CFBundleVersion</key>
\t<string>{ver}</string>
\t<key>CFBundleShortVersionString</key>
\t<string>{ver}</string>
\t<key>CFBundleInfoDictionaryVersion</key>
\t<string>6.0</string>
\t<key>CFBundlePackageType</key>
\t<string>APPL</string>
\t<key>CFBundleSignature</key>
\t<string>????</string>
\t<key>CFBundleExecutable</key>
\t<string>kejian-ui</string>
\t<key>CFBundleIconFile</key>
\t<string>AppIcon</string>
\t<key>LSMinimumSystemVersion</key>
\t<string>13.0</string>
\t<key>LSApplicationCategoryType</key>
\t<string>public.app-category.productivity</string>
\t<key>NSHighResolutionCapable</key>
\t<true/>
\t<key>NSSupportsAutomaticGraphicsSwitching</key>
\t<true/>
</dict>
</plist>
"""

stage = os.path.join(work, "stage")
verify_dir = os.path.join(work, "verify")
app_contents = os.path.join(stage, f"{app_name}.app", "Contents")
macos_dir = os.path.join(app_contents, "MacOS")
res_dir = os.path.join(app_contents, "Resources")
os.makedirs(macos_dir, exist_ok=True)
os.makedirs(res_dir, exist_ok=True)

with open(os.path.join(app_contents, "Info.plist"), "w", encoding="utf-8") as f:
    f.write(info_plist)
with open(os.path.join(app_contents, "PkgInfo"), "wb") as f:
    f.write(b"APPL????")
shutil.copy2(icns_src, os.path.join(res_dir, "AppIcon.icns"))

localized_entries = [
    ("zh-Hans.lproj", display_name_zh),
    ("zh_CN.lproj", display_name_zh),
    ("zh-Hant.lproj", display_name_zh_hant),
    ("en.lproj", display_name_zh),
    ("Base.lproj", display_name_zh),
]
for lproj, localized_name in localized_entries:
    ldir = os.path.join(res_dir, lproj)
    os.makedirs(ldir, exist_ok=True)
    with open(os.path.join(ldir, "InfoPlist.strings"), "w", encoding="utf-16") as lf:
        lf.write(f'"CFBundleDisplayName" = "{localized_name}";\n"CFBundleName" = "{localized_name}";\n')

for src, name in [(ui_src, "kejian-ui"), (cli_src, "kejian-cli")]:
    dst = os.path.join(macos_dir, name)
    shutil.copy2(src, dst)
    os.chmod(dst, 0o755)

if app_only == "1":
    s_app = os.path.join(stage, f"{app_name}.app")
    s_ui = os.path.join(macos_dir, "kejian-ui")
    s_cli = os.path.join(macos_dir, "kejian-cli")
    s_icns = os.path.join(res_dir, "AppIcon.icns")
    assert sha256(ui_src) == sha256(s_ui), "kejian-ui SHA-256 mismatch after .app staging"
    assert sha256(cli_src) == sha256(s_cli), "kejian-cli SHA-256 mismatch after .app staging"
    assert sha256(icns_src) == sha256(s_icns), "AppIcon.icns SHA-256 mismatch after .app staging"
    assert stat.S_IMODE(os.lstat(s_ui).st_mode) == 0o755, "kejian-ui mode lost"
    assert stat.S_IMODE(os.lstat(s_cli).st_mode) == 0o755, "kejian-cli mode lost"

    # 清理此前中断遗留的 .new.* / .old.* 临时目录（UX P2-7）
    for pattern in (f"{app_path}.new.*", f"{app_path}.old.*"):
        for stale in glob.glob(pattern):
            shutil.rmtree(stale, ignore_errors=True)

    tmp_app = f"{app_path}.new.{os.getpid()}"
    old_app = f"{app_path}.old.{os.getpid()}"
    shutil.copytree(s_app, tmp_app, symlinks=True)
    if os.path.exists(app_path):
        os.rename(app_path, old_app)
    try:
        os.rename(tmp_app, app_path)
    except Exception:
        if os.path.exists(old_app) and not os.path.exists(app_path):
            os.rename(old_app, app_path)
        raise
    if os.path.exists(old_app):
        shutil.rmtree(old_app)

    # 刷新 bundle 及各 .lproj 目录 mtime，促使 macOS Finder / LaunchServices / SMB 失效旧元数据缓存
    for d in [
        app_path,
        os.path.join(app_path, "Contents"),
        os.path.join(app_path, "Contents", "MacOS"),
        os.path.join(app_path, "Contents", "Resources"),
        *[os.path.join(app_path, "Contents", "Resources", lproj) for lproj, _ in localized_entries],
    ]:
        os.utime(d, None)

    f_ui = os.path.join(app_path, "Contents", "MacOS", "kejian-ui")
    f_cli = os.path.join(app_path, "Contents", "MacOS", "kejian-cli")
    if audit_py and os.path.isfile(audit_py):
        print(run(["python3", audit_py, "macos", f_ui, "--arch", "arm64"]).stdout.strip())
        print(run(["python3", audit_py, "macos", f_cli, "--arch", "arm64"]).stdout.strip())
    else:
        print("INFO: AUDIT_SCRIPT not set; skipping Mach-O audit.")

    total_bytes = sum(
        os.path.getsize(os.path.join(root, fn))
        for root, _, files in os.walk(app_path)
        for fn in files
    )
    print(f"APP OK: {app_path} ({total_bytes} bytes, {total_bytes / (1024 * 1024):.2f} MiB)")
    print(f"  kejian-ui:  {os.path.getsize(f_ui)} bytes  sha256={sha256(f_ui)}")
    print(f"  kejian-cli: {os.path.getsize(f_cli)} bytes  sha256={sha256(f_cli)}")
    sys.exit(0)

os.symlink("/Applications", os.path.join(stage, "Applications"))

raw_iso = os.path.join(work, "raw.iso")
hfs_path = os.path.join(work, "HFSPLUS_Hybrid.hfs")
run(["xorriso", "-as", "mkisofs", "-V", vol_name, "-hfsplus",
     "-apm-block-size", "2048", "-R", "-D", "-no-pad", "-o", raw_iso, stage])

with open(raw_iso, "rb") as f:
    ddm = f.read(4)
    bsz = struct.unpack(">H", ddm[2:4])[0]
    assert ddm[:2] == b"ER" and bsz == 2048, f"Unexpected DDM: {ddm!r}"
    found = None
    i = 1
    while True:
        f.seek(bsz * i)
        ent = f.read(512)
        if ent[:2] != b"PM":
            break
        _, _, map_blks, start_blk, blk_cnt = struct.unpack(">2sHIII", ent[:16])
        if ent[48:80].split(b"\x00", 1)[0] == b"Apple_HFS":
            found = (start_blk * bsz, blk_cnt * bsz)
            break
        i += 1
        if i > map_blks:
            break
    assert found is not None, "Apple_HFS partition not found in APM"
    off, length = found
    f.seek(off)
    remaining = length
    with open(hfs_path, "wb") as out:
        while remaining > 0:
            chunk = f.read(min(1 << 20, remaining))
            if not chunk:
                raise RuntimeError("Truncated raw.iso")
            out.write(chunk)
            remaining -= len(chunk)

with open(hfs_path, "rb") as f:
    f.seek(1024)
    vhb = f.read(512)
assert vhb[:2] in (b"H+", b"HX"), f"Bad HFS+ signature: {vhb[:2]!r}"
block_size, total_blocks = struct.unpack(">II", vhb[40:48])
vol_size = block_size * total_blocks

run(["/sbin/fsck.hfsplus", "-y", hfs_path], check=False)
os.truncate(hfs_path, vol_size)
res_n = run(["/sbin/fsck.hfsplus", "-n", hfs_path], check=True)
assert f"The volume {vol_name} appears to be OK." in (res_n.stdout + res_n.stderr), res_n.stdout + res_n.stderr

new_dmg = dmg_path + ".new"
if os.path.exists(new_dmg):
    os.remove(new_dmg)
run([dmg_bin, hfs_path, new_dmg])

res_t = run(["7z", "t", new_dmg], check=True)
combined_t = res_t.stdout + res_t.stderr
assert "Everything is Ok" in combined_t and "Warning" not in combined_t and "Error" not in combined_t, combined_t

os.makedirs(verify_dir, exist_ok=True)
run(["7z", "x", "-y", f"-o{verify_dir}", new_dmg])
v_root = os.path.join(verify_dir, vol_name)
v_contents = os.path.join(v_root, f"{app_name}.app", "Contents")
v_ui = os.path.join(v_contents, "MacOS", "kejian-ui")
v_cli = os.path.join(v_contents, "MacOS", "kejian-cli")
v_icns = os.path.join(v_contents, "Resources", "AppIcon.icns")

assert sha256(ui_src) == sha256(v_ui), "kejian-ui SHA-256 mismatch after DMG round-trip"
assert sha256(cli_src) == sha256(v_cli), "kejian-cli SHA-256 mismatch after DMG round-trip"
assert sha256(icns_src) == sha256(v_icns), "AppIcon.icns SHA-256 mismatch after DMG round-trip"
assert stat.S_IMODE(os.lstat(v_ui).st_mode) == 0o755, "kejian-ui mode lost"
assert stat.S_IMODE(os.lstat(v_cli).st_mode) == 0o755, "kejian-cli mode lost"
apps_link = os.path.join(v_root, "Applications")
assert os.path.islink(apps_link), "Applications symlink missing"
with open(hfs_path, "rb") as f:
    assert b"/Applications" in f.read(), "Raw HFS+ missing /Applications symlink target"

if audit_py and os.path.isfile(audit_py):
    print(run(["python3", audit_py, "macos", v_ui, "--arch", "arm64"]).stdout.strip())
    print(run(["python3", audit_py, "macos", v_cli, "--arch", "arm64"]).stdout.strip())
else:
    print("INFO: AUDIT_SCRIPT not set; skipping Mach-O post-DMG audit.")

os.replace(new_dmg, dmg_path)
digest = sha256(dmg_path)
with open(dmg_path + ".sha256", "w", encoding="utf-8") as f:
    f.write(f"{digest}  {os.path.basename(dmg_path)}\n")
size_mb = os.path.getsize(dmg_path) / (1024 * 1024)
print(f"DMG OK: {dmg_path} ({os.path.getsize(dmg_path)} bytes, {size_mb:.2f} MiB)")
print(f"SHA256: {digest}")
PY
