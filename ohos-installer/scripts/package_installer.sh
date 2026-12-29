#!/usr/bin/env bash
# Package the standalone HarmonyOS On-Device Installer (fun.oboard.harmonios.installer).
#
# Usage:
#   ./ohos-installer/scripts/package_installer.sh                    # Build unsigned HAP -> ohos-installer/dist/
#   ./ohos-installer/scripts/package_installer.sh --sign             # Also sign via cached cert/profile (or Huawei OAuth fallback)
#   ./ohos-installer/scripts/package_installer.sh --install          # Sign and install onto default hdc target
#   ./ohos-installer/scripts/package_installer.sh --install 10.0.0.140:37269
#   ./ohos-installer/scripts/package_installer.sh --deploy-sim 10.0.0.140:37269  # Rebuild runtime + sign + install + updateRuntime + launch simulator
#   ./ohos-installer/scripts/package_installer.sh --deploy-sim 10.0.0.140:37269 --wait-sim 30 --dump-prefix /tmp/sim_out
#   ./ohos-installer/scripts/package_installer.sh --wait-sim 30      # Wait N seconds after launch, dump hilog & summary
#   ./ohos-installer/scripts/package_installer.sh --dump-prefix P    # Save <P>.jpeg and <P>.log when --wait-sim is active
#   ./ohos-installer/scripts/package_installer.sh --rebuild-runtime  # Rebuild changed runtime templates first (hmruntime + harmonios if needed)
#   ./ohos-installer/scripts/package_installer.sh --rebuild-all      # Force rebuild both harmonios and hmruntime templates
#   ./ohos-installer/scripts/package_installer.sh --release-pack     # Deflate level 6 + LTO/single-CGU release Rust build
#   ./ohos-installer/scripts/package_installer.sh --no-daemon        # Pass --no-daemon to hvigorw
#   ./ohos-installer/scripts/package_installer.sh --refresh-cert     # Force refresh Huawei Cloud signing certificate/profile
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
INST_DIR="$(cd "$SCRIPT_DIR/.." && pwd)"
ROOT_DIR="$(cd "$INST_DIR/.." && pwd)"
OHOS_SDK="${OHOS_NDK_HOME:-/Applications/DevEco-Studio.app/Contents/sdk/default/openharmony}"
if [ -z "${HVIGORW:-}" ]; then
  if [ -x "/Applications/DevEco-Studio.app/Contents/tools/hvigor/bin/hvigorw" ]; then
    HVIGORW="/Applications/DevEco-Studio.app/Contents/tools/hvigor/bin/hvigorw"
  else
    HVIGORW="$(command -v hvigorw || true)"
  fi
fi
if [ -z "${OHPM:-}" ]; then
  if [ -x "/Applications/DevEco-Studio.app/Contents/tools/ohpm/bin/ohpm" ]; then
    OHPM="/Applications/DevEco-Studio.app/Contents/tools/ohpm/bin/ohpm"
  else
    OHPM="$(command -v ohpm || true)"
  fi
fi
DIST_DIR="$INST_DIR/dist"

DO_SIGN=0
DO_INSTALL=0
DEPLOY_SIM=0
WAIT_SIM=0
DUMP_PREFIX=""
INSTALL_TARGET=""
REBUILD_RUNTIME=0
REBUILD_ALL=0
RELEASE_PACK=0
HVIGOR_DAEMON_ARG=""
REFRESH_CERT=0

while [ $# -gt 0 ]; do
  case "$1" in
    --sign)
      DO_SIGN=1
      shift
      ;;
    --install)
      DO_SIGN=1
      DO_INSTALL=1
      if [ $# -ge 2 ] && [[ "$2" != --* ]]; then
        INSTALL_TARGET="$2"
        shift 2
      else
        shift
      fi
      ;;
    --deploy-sim)
      DO_SIGN=1
      DO_INSTALL=1
      REBUILD_RUNTIME=1
      DEPLOY_SIM=1
      if [ $# -ge 2 ] && [[ "$2" != --* ]]; then
        INSTALL_TARGET="$2"
        shift 2
      else
        shift
      fi
      ;;
    --wait-sim)
      if [ $# -lt 2 ]; then
        echo "Missing value for --wait-sim" >&2
        exit 1
      fi
      WAIT_SIM="$2"
      shift 2
      ;;
    --dump-prefix)
      if [ $# -lt 2 ]; then
        echo "Missing value for --dump-prefix" >&2
        exit 1
      fi
      DUMP_PREFIX="$2"
      shift 2
      ;;
    --rebuild-runtime)
      REBUILD_RUNTIME=1
      shift
      ;;
    --rebuild-all)
      REBUILD_RUNTIME=1
      REBUILD_ALL=1
      shift
      ;;
    --release-pack)
      RELEASE_PACK=1
      shift
      ;;
    --no-daemon)
      HVIGOR_DAEMON_ARG="--no-daemon"
      shift
      ;;
    --refresh-cert)
      REFRESH_CERT=1
      shift
      ;;
    -h|--help)
      sed -n '2,15p' "$0" | sed 's/^# \{0,1\}//'
      exit 0
      ;;
    *)
      echo "Unknown option: $1" >&2
      exit 1
      ;;
  esac
done

now_s() {
  perl -MTime::HiRes=time -e 'printf "%.3f", time'
}

fmt_elapsed() {
  perl -e 'printf "%.2fs", $ARGV[1] - $ARGV[0]' "$1" "$2"
}

sha256_file() {
  if command -v shasum >/dev/null 2>&1; then
    shasum -a 256 "$1"
  else
    sha256sum "$1"
  fi
}

hdc_cmd() {
  if [ -n "$INSTALL_TARGET" ]; then
    hdc -t "$INSTALL_TARGET" "$@"
  else
    hdc "$@"
  fi
}

is_newer_than() {
  local target="$1"
  shift
  [ -f "$target" ] || return 0
  local hit=""
  for path in "$@"; do
    [ -e "$path" ] || continue
    hit="$(find "$path" \
      \( -name target -o -name build -o -name .cxx -o -name oh_modules -o -name .git \) -prune \
      -o -type f -newer "$target" -print -quit 2>/dev/null || true)"
    if [ -n "$hit" ]; then
      return 0
    fi
  done
  return 1
}

TOTAL_T0="$(now_s)"

HAP_COMPRESS_LEVEL=1
if [ "$RELEASE_PACK" -eq 1 ]; then
  HAP_COMPRESS_LEVEL=6
  export HM_DISABLE_RUST_INCREMENTAL=1
else
  unset HM_DISABLE_RUST_INCREMENTAL || true
fi

# Ensure host converter CLI is up to date without invoking cargo run on every step
CONVERTER_BIN="$ROOT_DIR/tools/converter/target/debug/harmonios"
if is_newer_than "$CONVERTER_BIN" \
  "$ROOT_DIR/tools/converter/src" \
  "$ROOT_DIR/tools/converter/Cargo.toml" \
  "$ROOT_DIR/tools/converter/Cargo.lock" \
  "$ROOT_DIR/crates/harmonios-format/src" \
  "$ROOT_DIR/crates/harmonios-format/Cargo.toml"; then
  T_STEP="$(now_s)"
  echo "==> [prep] Building host harmonios converter CLI..."
  RUSTC_WRAPPER="" CARGO_INCREMENTAL=1 cargo build --quiet \
    --manifest-path "$ROOT_DIR/tools/converter/Cargo.toml" --bin harmonios
  echo "    built converter in $(fmt_elapsed "$T_STEP" "$(now_s)")"
fi
export HARMONIOS_TOOLS_BINARY="$CONVERTER_BIN"

HARMONIOS_HAP_OUT="$ROOT_DIR/harmonios/build/default/outputs/default/harmonios-default-unsigned.hap"
HMRUNTIME_HSP_OUT="$ROOT_DIR/hmruntime/build/default/outputs/default/hmruntime-default-unsigned.hsp"

if [ "$REBUILD_RUNTIME" -eq 1 ]; then
  T_STEP="$(now_s)"
  echo "==> [0/4] Rebuilding runtime unsigned templates..."
  if [ ! -d "$ROOT_DIR/oh_modules" ]; then
    (cd "$ROOT_DIR" && "$OHPM" install --all)
  fi
  if [ "$REBUILD_ALL" -eq 1 ] || is_newer_than "$HARMONIOS_HAP_OUT" \
    "$ROOT_DIR/harmonios/src" \
    "$ROOT_DIR/harmonios/build-profile.json5" \
    "$ROOT_DIR/harmonios/oh-package.json5" \
    "$ROOT_DIR/AppScope/resources"; then
    echo "    -> harmonios (default@PackageHap)"
    (cd "$ROOT_DIR" && "$HVIGORW" default@PackageHap -p module=harmonios@default -p product=default $HVIGOR_DAEMON_ARG)
  else
    echo "    -> harmonios UP-TO-DATE (skipped)"
  fi

  echo "    -> hmruntime (default@PackageHsp)"
  (cd "$ROOT_DIR" && "$HVIGORW" default@PackageHsp -p module=hmruntime@default -p product=default $HVIGOR_DAEMON_ARG)
  echo "    [0/4] finished in $(fmt_elapsed "$T_STEP" "$(now_s)")"
fi

T_STEP="$(now_s)"
echo "==> [1/4] Syncing unsigned runtime & guest templates..."
TMPL_DST="$INST_DIR/entry/src/main/resources/rawfile/templates"
mkdir -p "$TMPL_DST"

copy_first() {
  local dst_name="$1"
  shift
  for cand in "$@"; do
    if [ -f "$cand" ]; then
      cp "$cand" "$TMPL_DST/$dst_name"
      echo "    $dst_name <- $cand"
      return 0
    fi
  done
  if [ -f "$TMPL_DST/$dst_name" ]; then
    echo "    $dst_name <- (existing in $TMPL_DST)"
    return 0
  fi
  echo "ERROR: missing required template $dst_name" >&2
  exit 1
}

copy_first "harmonios-unsigned.hap" \
  "$HARMONIOS_HAP_OUT"

copy_first "hmruntime-unsigned.hsp" \
  "$HMRUNTIME_HSP_OUT"

copy_first "guest-shell-unsigned.hap" \
  "$ROOT_DIR/apps/guest_shell_00000000000/build/default/outputs/default/guest_shell_00000000000-default-unsigned.hap"

IOSCACHE_SHELL_CAND=""
if [ ! -f "$ROOT_DIR/ioscache/libs/arm64-v8a/libhm_ioscache.so" ]; then
  IOSCACHE_SHELL_CAND="$ROOT_DIR/ioscache/build/default/outputs/default/ioscache-default-unsigned.hsp"
fi
copy_first "ioscache-shell-unsigned.hsp" \
  ${IOSCACHE_SHELL_CAND:+"$IOSCACHE_SHELL_CAND"}

# Clean up legacy or stray templates (e.g. HarmoniosHome.ipa, signed hmruntime.hsp)
# so hvigor never bundles duplicate/stale HAP/HSP payloads into rawfile/templates/.
rm -f "$TMPL_DST/HarmoniosHome.ipa" "$TMPL_DST/hmruntime.hsp"
find "$TMPL_DST" -maxdepth 1 -type f \( -name '*.hap' -o -name '*.hsp' -o -name '*.ipa' \) \
  ! -name 'harmonios-unsigned.hap' \
  ! -name 'hmruntime-unsigned.hsp' \
  ! -name 'guest-shell-unsigned.hap' \
  ! -name 'ioscache-shell-unsigned.hsp' \
  -delete

# Strip leaked dev target/sysroot/x86_64/sourceMaps from bundled harmonios-unsigned.hap,
# then auto-bump AppScope/app.json5 versionCode whenever runtime payload hash changes,
# and stamp the authoritative versionCode into all 4 bundled templates (100% pure Rust).
"$CONVERTER_BIN" slim-installer-templates "$ROOT_DIR/AppScope/app.json5" "$INST_DIR/runtime-version.json" "$TMPL_DST"
echo "    [1/4] finished in $(fmt_elapsed "$T_STEP" "$(now_s)")"

T_STEP="$(now_s)"
INST_RUST_LIB="$INST_DIR/rust/target/aarch64-unknown-linux-ohos/release/libharmonios_ohos_installer.a"
if is_newer_than "$INST_RUST_LIB" \
  "$INST_DIR/rust/src" \
  "$INST_DIR/rust/Cargo.toml" \
  "$INST_DIR/rust/Cargo.lock" \
  "$INST_DIR/rust/.cargo" \
  "$ROOT_DIR/tools/installer-core/src" \
  "$ROOT_DIR/tools/installer-core/Cargo.toml" \
  "$ROOT_DIR/tools/converter/src" \
  "$ROOT_DIR/tools/converter/Cargo.toml" \
  "$ROOT_DIR/crates/harmonios-format/src" \
  "$ROOT_DIR/crates/harmonios-format/Cargo.toml" \
  "$ROOT_DIR/crates/hapsigner/src" \
  "$ROOT_DIR/crates/aea-tools/src" \
  "$ROOT_DIR/tools/converter/ext/apfs/src" \
  "$ROOT_DIR/crates/muka_rust_hdc/hdc/src"; then
  echo "==> [2/4] Cross-compiling harmonios-ohos-installer (aarch64-unknown-linux-ohos)..."
  if [ "$RELEASE_PACK" -eq 1 ]; then
    OHOS_NDK_HOME="$OHOS_SDK" \
    CC_aarch64_unknown_linux_ohos="$OHOS_SDK/native/llvm/bin/clang" \
    CXX_aarch64_unknown_linux_ohos="$OHOS_SDK/native/llvm/bin/clang++" \
    AR_aarch64_unknown_linux_ohos="$OHOS_SDK/native/llvm/bin/llvm-ar" \
    CFLAGS_aarch64_unknown_linux_ohos="--target=aarch64-linux-ohos --sysroot=$OHOS_SDK/native/sysroot" \
    CARGO_TARGET_AARCH64_UNKNOWN_LINUX_OHOS_LINKER="$INST_DIR/rust/ohos-aarch64-clang.sh" \
    CARGO_TARGET_AARCH64_UNKNOWN_LINUX_OHOS_AR="$INST_DIR/rust/ohos-aarch64-ar.sh" \
    RUSTC_WRAPPER="" cargo build \
      --manifest-path "$INST_DIR/rust/Cargo.toml" \
      --target aarch64-unknown-linux-ohos \
      --release --lib
  else
    OHOS_NDK_HOME="$OHOS_SDK" \
    CC_aarch64_unknown_linux_ohos="$OHOS_SDK/native/llvm/bin/clang" \
    CXX_aarch64_unknown_linux_ohos="$OHOS_SDK/native/llvm/bin/clang++" \
    AR_aarch64_unknown_linux_ohos="$OHOS_SDK/native/llvm/bin/llvm-ar" \
    CFLAGS_aarch64_unknown_linux_ohos="--target=aarch64-linux-ohos --sysroot=$OHOS_SDK/native/sysroot" \
    CARGO_TARGET_AARCH64_UNKNOWN_LINUX_OHOS_LINKER="$INST_DIR/rust/ohos-aarch64-clang.sh" \
    CARGO_TARGET_AARCH64_UNKNOWN_LINUX_OHOS_AR="$INST_DIR/rust/ohos-aarch64-ar.sh" \
    CARGO_INCREMENTAL=1 \
    CARGO_PROFILE_RELEASE_LTO=off \
    CARGO_PROFILE_RELEASE_CODEGEN_UNITS=16 \
    RUSTC_WRAPPER="" cargo build \
      --manifest-path "$INST_DIR/rust/Cargo.toml" \
      --target aarch64-unknown-linux-ohos \
      --release --lib
  fi
else
  echo "==> [2/4] harmonios-ohos-installer UP-TO-DATE (skipped cross-compile)"
fi
echo "    [2/4] finished in $(fmt_elapsed "$T_STEP" "$(now_s)")"

T_STEP="$(now_s)"
echo "==> [3/4] Assembling HarmonyOS Installer HAP..."
if [ ! -d "$INST_DIR/entry/oh_modules" ]; then
  (cd "$INST_DIR" && "$OHPM" install --all)
fi
(cd "$INST_DIR" && "$HVIGORW" default@PackageHap -p module=entry@default -p product=default $HVIGOR_DAEMON_ARG)

UNSIGNED_HAP="$INST_DIR/entry/build/default/outputs/default/entry-default-unsigned.hap"

# Recompress large rawfile templates & native libs inside the unsigned HAP (100% pure Rust)
HM_HAP_COMPRESS_LEVEL="$HAP_COMPRESS_LEVEL" "$CONVERTER_BIN" optimize-installer-hap "$UNSIGNED_HAP"

mkdir -p "$DIST_DIR"
VCODE="$(perl -ne 'if (/"versionCode"\s*:\s*(\d+)/) { print $1; exit 0 }' "$INST_DIR/runtime-version.json" "$ROOT_DIR/AppScope/app.json5")"
if [ -z "$VCODE" ]; then
  echo "ERROR: failed to read versionCode from runtime-version.json / AppScope/app.json5" >&2
  exit 1
fi
rm -f "$DIST_DIR"/*.hap
OUT_UNSIGNED="$DIST_DIR/Installer-${VCODE}-unsigned.hap"
cp "$UNSIGNED_HAP" "$OUT_UNSIGNED"
echo "    [3/4] finished in $(fmt_elapsed "$T_STEP" "$(now_s)")"

T_STEP="$(now_s)"
if [ "$DO_SIGN" -eq 1 ]; then
  echo "==> [4/4] Signing HAP via hapsigner..."
  SIGNER_BIN="$ROOT_DIR/tools/installer-core/target/debug/examples/sign_ohos_installer"
  if is_newer_than "$SIGNER_BIN" \
    "$ROOT_DIR/tools/installer-core/src" \
    "$ROOT_DIR/tools/installer-core/examples" \
    "$ROOT_DIR/tools/installer-core/Cargo.toml" \
    "$ROOT_DIR/tools/converter/src" \
    "$ROOT_DIR/tools/converter/Cargo.toml" \
    "$ROOT_DIR/crates/harmonios-format/src" \
    "$ROOT_DIR/crates/harmonios-format/Cargo.toml"; then
    (cd "$ROOT_DIR" && RUSTC_WRAPPER="" CARGO_INCREMENTAL=1 cargo build --quiet \
      --manifest-path tools/installer-core/Cargo.toml \
      --example sign_ohos_installer)
  fi
  SIGN_ARGS=()
  if [ "$REFRESH_CERT" -eq 1 ]; then
    SIGN_ARGS+=(--refresh-cert)
  fi
  (cd "$ROOT_DIR" && "$SIGNER_BIN" ${SIGN_ARGS[@]+"${SIGN_ARGS[@]}"})
  SIGNED_HAP="$INST_DIR/entry/build/default/outputs/default/entry-default-signed.hap"
  OUT_SIGNED="$DIST_DIR/Installer-${VCODE}-signed.hap"
  cp "$SIGNED_HAP" "$OUT_SIGNED"
  echo "Signed HAP: $OUT_SIGNED"
  sha256_file "$OUT_SIGNED"

  if [ "$DO_INSTALL" -eq 1 ]; then
    echo "==> Stopping existing Harmonios processes on device..."
    hdc_cmd shell "aa force-stop fun.oboard.harmonios; aa force-stop fun.oboard.harmonios.installer" || true
    echo "==> Installing onto device..."
    hdc_cmd install -r "$OUT_SIGNED"
  fi
  echo "    [4/4] finished in $(fmt_elapsed "$T_STEP" "$(now_s)")"
else
  echo "==> [4/4] Done (unsigned)."
fi

if [ "$DEPLOY_SIM" -eq 1 ]; then
  JOB_ID="upd_$(date +%s)"
  T_STEP="$(now_s)"
  echo "==> [5/5] Triggering on-device updateRuntime (job=$JOB_ID)..."
  hdc_cmd shell "hilog -r; aa force-stop fun.oboard.harmonios; aa start -b fun.oboard.harmonios.installer -m entry -a InstallerAbility --ps cliAction updateRuntime --ps cliJobId $JOB_ID"
  UPDATED=0
  for _ in $(seq 1 35); do
    sleep 1
    if hdc_cmd shell "hilog -x" 2>/dev/null | grep -q "InstallBundle finished -n fun.oboard.harmonios"; then
      UPDATED=1
      break
    fi
  done
  if [ "$UPDATED" -ne 1 ]; then
    echo "ERROR: updateRuntime timed out waiting for InstallBundle finished" >&2
    hdc_cmd shell "hilog -x" | grep -E "updateRuntime|InstallBundle|Installer" | tail -n 20 >&2 || true
    exit 1
  fi
  echo "    updateRuntime installed cleanly in $(fmt_elapsed "$T_STEP" "$(now_s)")"
  echo "==> Launching HarmoniosAbility..."
  LAUNCH_OUT="$(hdc_cmd shell "hilog -r; aa force-stop fun.oboard.harmonios; aa start -b fun.oboard.harmonios -m harmonios -a HarmoniosAbility" 2>&1 || true)"
  printf '%s\n' "$LAUNCH_OUT"
  if printf '%s\n' "$LAUNCH_OUT" | grep -qE 'Error Code:|error: failed'; then
    echo "ERROR: HarmoniosAbility launch blocked/failed; aborting before wait." >&2
    exit 1
  fi

  if [ "$WAIT_SIM" -gt 0 ] 2>/dev/null; then
    echo "==> Waiting ${WAIT_SIM}s before capturing simulator state..."
    sleep "$WAIT_SIM"
    if [ -n "$DUMP_PREFIX" ]; then
      mkdir -p "$(dirname "$DUMP_PREFIX")"
      hdc_cmd shell "snapshot_display -f /data/local/tmp/sim_latest.jpeg" >/dev/null
      hdc_cmd file recv /data/local/tmp/sim_latest.jpeg "${DUMP_PREFIX}.jpeg"
      hdc_cmd shell "hilog -x" > "${DUMP_PREFIX}.log"
      echo "Saved screenshot: ${DUMP_PREFIX}.jpeg"
      echo "Saved hilog:      ${DUMP_PREFIX}.log"
      echo "Summary:"
      echo "  backboardd scanout: $(grep -c "backboardd scanout" "${DUMP_PREFIX}.log" || true)"
      grep -E "SimKeychainOpen|SimSecdReply|VPM fault pid=|SimXpcWait" "${DUMP_PREFIX}.log" \
        | grep -v "console" | grep -v "Workqueue" | head -n 30 || true
    else
      TMP_LOG="$(mktemp)"
      hdc_cmd shell "hilog -x" > "$TMP_LOG"
      echo "Summary:"
      echo "  backboardd scanout: $(grep -c "backboardd scanout" "$TMP_LOG" || true)"
      grep -E "SimKeychainOpen|SimSecdReply|VPM fault pid=|SimXpcWait" "$TMP_LOG" \
        | grep -v "console" | grep -v "Workqueue" | head -n 30 || true
      rm -f "$TMP_LOG"
    fi
  fi
fi

echo "Unsigned HAP: $OUT_UNSIGNED"
sha256_file "$OUT_UNSIGNED"
echo "Total elapsed: $(fmt_elapsed "$TOTAL_T0" "$(now_s)")"
