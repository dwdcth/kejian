#!/usr/bin/env bash
# Linux-hosted macOS ARM64 release build & UDIF UDZO .dmg packager for sjgl.
# Uses cargo-zigbuild + MacOSX14.5.sdk + Pillow (.icns) + xorriso + fsck.hfsplus + libdmg-hfsplus.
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
APP_NAME="sjgl"
APP_ID="io.sjgl.desktop"
VOL_NAME="sjgl"
DMG_PATH="$OUT_DIR/${APP_NAME}-${VERSION}-arm64.dmg"
APP_PATH="$OUT_DIR/${APP_NAME}.app"
ICON_PREVIEW="${ICON_PREVIEW:-/tmp/sjgl-icns-preview.png}"

command -v python3 >/dev/null 2>&1 || { echo "Missing required tool: python3" >&2; exit 1; }
test -n "$SDK" && test -d "$SDK" || { echo "Missing macOS SDK. Set MACOS_SDK=/path/to/MacOSX14.5.sdk." >&2; exit 1; }
if [[ "$APP_ONLY" != "1" ]]; then
  for req in xorriso 7z; do
    command -v "$req" >/dev/null 2>&1 || { echo "Missing required tool: $req" >&2; exit 1; }
  done
  test -x /sbin/fsck.hfsplus || { echo "Missing /sbin/fsck.hfsplus" >&2; exit 1; }
  test -n "$DMG_BIN" && test -x "$DMG_BIN" || { echo "Missing dmg tool. Set DMG_BIN=/path/to/dmg (from libdmg-hfsplus)." >&2; exit 1; }
fi

mkdir -p "$OUT_DIR"

echo "=== [1/3] Build $TARGET release binaries (sjgl-ui, sjgl-cli) ==="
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
      -j 4 --bin sjgl-ui --bin sjgl-cli --target "$TARGET"
)

UI_BIN="$TARGET_DIR/$TARGET/release/sjgl-ui"
CLI_BIN="$TARGET_DIR/$TARGET/release/sjgl-cli"
if [[ -n "$AUDIT" && -f "$AUDIT" ]]; then
  python3 "$AUDIT" macos "$UI_BIN" --arch arm64
  python3 "$AUDIT" macos "$CLI_BIN" --arch arm64
else
  echo "INFO: AUDIT_SCRIPT not set; skipping Mach-O pre-audit."
fi

WORK="$(mktemp -d /tmp/sjgl-dmg-work.XXXXXX)"
cleanup() {
  rm -rf "$WORK"
}
trap cleanup EXIT

echo "=== [2/3] Generate HIG AppIcon.icns ==="
ICNS_PATH="$WORK/AppIcon.icns"
if [[ "$APP_ONLY" == "1" ]]; then
  ICON_PREVIEW="$WORK/icns-preview.png"
fi
python3 - "$ICNS_PATH" "$ICON_PREVIEW" <<'PY'
import sys
from PIL import Image, ImageDraw, ImageFilter

icns_out, preview_out = sys.argv[1], sys.argv[2]

# Big Sur+ HIG icon grid: 1024x1024 canvas, 824x824 squircle body (100px margin)
CANVAS = 1024
BODY = 824
MARGIN = (CANVAS - BODY) // 2
SS = 4  # 4x supersampling for crisp vector-grade edges

# 1. Squircle alpha mask (|x|^5 + |y|^5 <= 1)
bw = BODY * SS
mask_hi = Image.new("L", (bw, bw), 0)
mpx = mask_hi.load()
half = bw / 2.0
inv_half = 1.0 / half
for y in range(bw):
    fy = abs((y + 0.5 - half) * inv_half)
    fy5 = fy ** 5
    if fy5 > 1.02:
        continue
    for x in range(bw):
        fx = abs((x + 0.5 - half) * inv_half)
        d = fx ** 5 + fy5
        if d <= 0.992:
            mpx[x, y] = 255
        elif d < 1.008:
            mpx[x, y] = int(max(0.0, min(1.0, (1.008 - d) / 0.016)) * 255)
sq_mask = mask_hi.resize((BODY, BODY), Image.Resampling.LANCZOS)

# 2. Vertical brand blue gradient anchored on #3B63D6 (top slightly brighter, bottom richer)
bg = Image.new("RGBA", (BODY, BODY))
bpx = bg.load()
top_rgb = (0x54, 0x7E, 0xEE)
bot_rgb = (0x28, 0x4A, 0xB2)
for y in range(BODY):
    t = y / max(1, BODY - 1)
    r = int(round(top_rgb[0] * (1.0 - t) + bot_rgb[0] * t))
    g = int(round(top_rgb[1] * (1.0 - t) + bot_rgb[1] * t))
    b = int(round(top_rgb[2] * (1.0 - t) + bot_rgb[2] * t))
    for x in range(BODY):
        bpx[x, y] = (r, g, b, 255)

# Apply subtle inner radial highlight near top-center for tactile depth
glow = Image.new("RGBA", (BODY, BODY), (0, 0, 0, 0))
gd = ImageDraw.Draw(glow)
gd.ellipse([int(BODY * 0.12), int(-BODY * 0.18), int(BODY * 0.88), int(BODY * 0.52)], fill=(255, 255, 255, 36))
glow = glow.filter(ImageFilter.GaussianBlur(radius=60))
bg = Image.alpha_composite(bg, glow)

# 3. Crisp 4x supersampled white clock glyph + top-right sync dot (matching crates/sjgl-ui/src/icon.rs)
glyph_hi = Image.new("RGBA", (bw, bw), (0, 0, 0, 0))
d = ImageDraw.Draw(glyph_hi)
cx = bw // 2
cy = bw // 2
ring_r = int(bw * 0.27)
ring_w = int(bw * 0.052)
d.ellipse([cx - ring_r, cy - ring_r, cx + ring_r, cy + ring_r], outline=(255, 255, 255, 255), width=ring_w)

hand_w = int(bw * 0.048)
# Hour hand pointing up
d.line([(cx, cy), (cx, cy - int(bw * 0.17))], fill=(255, 255, 255, 255), width=hand_w)
# Minute hand pointing right
d.line([(cx, cy), (cx + int(bw * 0.16), cy)], fill=(255, 255, 255, 255), width=hand_w)
# Rounded caps & center hub
cap_r = hand_w // 2
for px, py in [(cx, cy), (cx, cy - int(bw * 0.17)), (cx + int(bw * 0.16), cy)]:
    d.ellipse([px - cap_r, py - cap_r, px + cap_r, py + cap_r], fill=(255, 255, 255, 255))

# Top-right sync dot (slightly bright mint/white accent matching icon.rs dot)
dot_cx = cx + int(bw * 0.23)
dot_cy = cy - int(bw * 0.23)
dot_r = int(bw * 0.072)
# Subtle cutout ring around dot for visual separation from clock rim
cut_r = dot_r + int(bw * 0.022)
d.ellipse([dot_cx - cut_r, dot_cy - cut_r, dot_cx + cut_r, dot_cy + cut_r], fill=(0x3F, 0x67, 0xD9, 255))
d.ellipse([dot_cx - dot_r, dot_cy - dot_r, dot_cx + dot_r, dot_cy + dot_r], fill=(255, 255, 255, 255))

glyph = glyph_hi.resize((BODY, BODY), Image.Resampling.LANCZOS)
body = Image.alpha_composite(bg, glyph)
body.putalpha(sq_mask)

# 4. Compose onto 1024x1024 canvas with Big Sur soft drop shadow
canvas = Image.new("RGBA", (CANVAS, CANVAS), (0, 0, 0, 0))
shadow_alpha = sq_mask.point(lambda a: int(round(a * 0.28)))
shadow = Image.new("RGBA", (CANVAS, CANVAS), (0, 0, 0, 0))
shadow_layer = Image.new("RGBA", (BODY, BODY), (10, 18, 40, 255))
shadow_layer.putalpha(shadow_alpha)
shadow.paste(shadow_layer, (MARGIN, MARGIN + 12))
shadow = shadow.filter(ImageFilter.GaussianBlur(radius=14))

canvas = Image.alpha_composite(canvas, shadow)
canvas.alpha_composite(body, dest=(MARGIN, MARGIN))

sizes = [(16, 16), (32, 32), (64, 64), (128, 128), (256, 256), (512, 512), (1024, 1024)]
canvas.save(icns_out, format="ICNS", sizes=sizes)

# Save 3-background visual preview sheet (dark Dock / mid-gray Cmd+Tab / light Dock + 36x36)
sheet = Image.new("RGB", (960, 340), (255, 255, 255))
sd = ImageDraw.Draw(sheet)
for idx, hex_bg in enumerate([(0x2C, 0x2E, 0x34), (0x8A, 0x8C, 0x90), (0xE8, 0xEA, 0xEE)]):
    x0 = idx * 320
    sd.rectangle([x0, 0, x0 + 320, 340], fill=hex_bg)
    big = canvas.resize((220, 220), Image.Resampling.LANCZOS)
    sheet.paste(big, (x0 + 50, 32), big)
    small = canvas.resize((36, 36), Image.Resampling.LANCZOS)
    sheet.paste(small, (x0 + 142, 276), small)
sheet.save(preview_out, format="PNG")
print(f"ICNS OK: {icns_out} (preview: {preview_out})")
PY

if [[ "$APP_ONLY" == "1" ]]; then
  echo "=== [3/3] Stage & verify ${APP_NAME}.app ==="
else
  echo "=== [3/3] Stage ${APP_NAME}.app & build verified UDIF UDZO .dmg ==="
fi
python3 - "$UI_BIN" "$CLI_BIN" "$ICNS_PATH" "$VERSION" "$APP_NAME" "$APP_ID" \
  "$VOL_NAME" "$DMG_BIN" "$AUDIT" "$WORK" "$DMG_PATH" "$APP_PATH" "$APP_ONLY" <<'PY'
import hashlib, os, shutil, stat, struct, subprocess, sys

(ui_src, cli_src, icns_src, ver, app_name, app_id,
 vol_name, dmg_bin, audit_py, work, dmg_path, app_path, app_only) = sys.argv[1:]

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
\t<string>zh_CN</string>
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
\t<string>sjgl-ui</string>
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

for src, name in [(ui_src, "sjgl-ui"), (cli_src, "sjgl-cli")]:
    dst = os.path.join(macos_dir, name)
    shutil.copy2(src, dst)
    os.chmod(dst, 0o755)

if app_only == "1":
    s_app = os.path.join(stage, f"{app_name}.app")
    s_ui = os.path.join(macos_dir, "sjgl-ui")
    s_cli = os.path.join(macos_dir, "sjgl-cli")
    s_icns = os.path.join(res_dir, "AppIcon.icns")
    assert sha256(ui_src) == sha256(s_ui), "sjgl-ui SHA-256 mismatch after .app staging"
    assert sha256(cli_src) == sha256(s_cli), "sjgl-cli SHA-256 mismatch after .app staging"
    assert sha256(icns_src) == sha256(s_icns), "AppIcon.icns SHA-256 mismatch after .app staging"
    assert stat.S_IMODE(os.lstat(s_ui).st_mode) == 0o755, "sjgl-ui mode lost"
    assert stat.S_IMODE(os.lstat(s_cli).st_mode) == 0o755, "sjgl-cli mode lost"

    tmp_app = f"{app_path}.new.{os.getpid()}"
    old_app = f"{app_path}.old.{os.getpid()}"
    if os.path.exists(tmp_app):
        shutil.rmtree(tmp_app)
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

    f_ui = os.path.join(app_path, "Contents", "MacOS", "sjgl-ui")
    f_cli = os.path.join(app_path, "Contents", "MacOS", "sjgl-cli")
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
    print(f"  sjgl-ui:  {os.path.getsize(f_ui)} bytes  sha256={sha256(f_ui)}")
    print(f"  sjgl-cli: {os.path.getsize(f_cli)} bytes  sha256={sha256(f_cli)}")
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

# Read exact HFS+ volume size from primary VHB at offset 1024 before fsck.hfsplus -y
with open(hfs_path, "rb") as f:
    f.seek(1024)
    vhb = f.read(512)
assert vhb[:2] in (b"H+", b"HX"), f"Bad HFS+ signature: {vhb[:2]!r}"
block_size, total_blocks = struct.unpack(">II", vhb[40:48])
vol_size = block_size * total_blocks

run(["/sbin/fsck.hfsplus", "-y", hfs_path], check=False)
# Critical: Linux fsck.hfsplus pads to 32 KiB cache-block boundary; truncate back to exact vol_size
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
v_ui = os.path.join(v_contents, "MacOS", "sjgl-ui")
v_cli = os.path.join(v_contents, "MacOS", "sjgl-cli")
v_icns = os.path.join(v_contents, "Resources", "AppIcon.icns")

assert sha256(ui_src) == sha256(v_ui), "sjgl-ui SHA-256 mismatch after DMG round-trip"
assert sha256(cli_src) == sha256(v_cli), "sjgl-cli SHA-256 mismatch after DMG round-trip"
assert sha256(icns_src) == sha256(v_icns), "AppIcon.icns SHA-256 mismatch after DMG round-trip"
assert stat.S_IMODE(os.lstat(v_ui).st_mode) == 0o755, "sjgl-ui mode lost"
assert stat.S_IMODE(os.lstat(v_cli).st_mode) == 0o755, "sjgl-cli mode lost"
apps_link = os.path.join(v_root, "Applications")
assert os.path.islink(apps_link), "Applications symlink missing"
link_target = os.readlink(apps_link)
print(f"Applications symlink extracted by 7z as: {link_target!r}")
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
