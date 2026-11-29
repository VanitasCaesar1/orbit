#!/usr/bin/env bash
# Builds CEF with H.264, AAC and HEVC, which the prebuilt binaries leave out,
# and with the patches in patches/cef, and lays it out the way cef-dll-sys
# expects. docs/codecs.md has the whole story: this needs a Mac, about 200GB
# of disk and most of a day.
#
#   scripts/build-cef-codecs.sh                    fetch, build and package
#   scripts/build-cef-codecs.sh --package ARCHIVE  only package a finished build
#
# ORBIT_CEF_WORK is where Chromium is checked out, ORBIT_CEF_OUTPUT where the
# result goes, and ORBIT_CEF_GN_EXTRA adds GN arguments for one build.
# Running it again picks up where a failed build stopped. The
# disk check then counts what the build already took against what it needs;
# ORBIT_CEF_DISK_GB sets another figure.
#
# After a CEF bump the first run needs ORBIT_CEF_FORCE_UPDATE=1: the checkout
# has no history, so automate-git.py will only move it to another Chromium by
# deleting it, build output included, and wants to be told. Leave it out when
# continuing that build.
set -euo pipefail

# The exact CEF the cef crate binds. A bump changes all three, and
# docs/release.md has the routine.
CEF_VERSION=158.0.6
CEF_BRANCH=8127
CEF_COMMIT=23f1736e2d5e65155607a588e09ab3efd254dd38

GN_DEFINES_FOR_CODECS="is_official_build=true proprietary_codecs=true ffmpeg_branding=Chrome"
REQUIRED_DISK_GB="${ORBIT_CEF_DISK_GB:-200}"
LAYOUT=cef_macos_aarch64

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
WORK="${ORBIT_CEF_WORK:-$HOME/cef-build}"
# Our changes to Chromium and CEF. chromium-*.patch is for chromium/src and
# cef-*.patch for the CEF inside it, each made with git diff in that tree.
PATCHES="$ROOT/patches/cef"
# A copy of each patch as it went in, which is what can take it out again
# once the one in the repo has changed.
APPLIED="$WORK/orbit-patches-applied"
OUTPUT="${ORBIT_CEF_OUTPUT:-$HOME/.local/share/cef-codecs}"

fail() {
  echo "error: $*" >&2
  exit 1
}

check_version_matches_the_crate() {
  grep -A1 '^name = "cef"$' "$ROOT/Cargo.lock" | grep -q "+$CEF_VERSION\"" ||
    fail "Cargo.lock's cef crate is not CEF $CEF_VERSION; update the pin at the top of this script"
}

check_machine() {
  [[ "$(uname -s)" == Darwin && "$(uname -m)" == arm64 ]] ||
    fail "this builds for Apple Silicon, on Apple Silicon"
  command -v xcodebuild >/dev/null || fail "Xcode is needed, see docs/codecs.md"
  # Chromium's checkout has files in Git LFS, and fails minutes in without it.
  command -v git-lfs >/dev/null || fail "git-lfs is needed: brew install git-lfs"
  # ANGLE compiles its Metal shaders, and Xcode leaves that toolchain out.
  xcrun -f metal >/dev/null 2>&1 ||
    fail "the Metal toolchain is needed: xcodebuild -downloadComponent MetalToolchain"
  mkdir -p "$WORK"
  # TypeScript looks for type packages in every folder above the sources, and
  # Chromium's WebUI build refuses the ones it did not list itself.
  local above
  above="$(cd "$WORK" && pwd)"
  while [[ "$above" != / ]]; do
    above="$(dirname "$above")"
    [[ ! -d "$above/node_modules/@types" ]] ||
      fail "$above/node_modules/@types would leak into the build: move $above/node_modules aside, or set ORBIT_CEF_WORK to a folder with none above it"
  done
  local free_gb used_gb
  free_gb=$(df -g "$WORK" | awk 'NR == 2 { print $4 }')
  # A build that is being continued has used some of what it needs already.
  used_gb=$(du -sg "$WORK" | cut -f1)
  [[ $((free_gb + used_gb)) -ge "$REQUIRED_DISK_GB" ]] ||
    fail "$WORK has ${free_gb}GB free and ${used_gb}GB of the build in it, the build needs ${REQUIRED_DISK_GB}GB"
  xcodebuild -version
}

tree_of_patch() {
  case "$(basename "$1")" in
    chromium-*.patch) echo "$WORK/chromium/src" ;;
    cef-*.patch) echo "$WORK/chromium/src/cef" ;;
    *) fail "$1 has to be named chromium-*.patch or cef-*.patch, for the tree it changes" ;;
  esac
}

# Brings the checkout to exactly the patches in the repo. Safe to run again:
# one that is in already is left alone, one that has changed or gone since is
# taken out first, and one that does not apply stops the build before it
# starts.
apply_patches() {
  local patch name tree
  mkdir -p "$APPLIED"
  shopt -s nullglob
  for patch in "$APPLIED"/*.patch; do
    name="$(basename "$patch")"
    cmp -s "$patch" "$PATCHES/$name" && continue
    tree="$(tree_of_patch "$patch")"
    # A checkout that was replaced since no longer has it.
    if git -C "$tree" apply --reverse --check "$patch" 2>/dev/null; then
      git -C "$tree" apply --reverse "$patch"
      echo "patch $name: took the earlier version out"
    fi
    rm "$patch"
  done
  for patch in "$PATCHES"/*.patch; do
    name="$(basename "$patch")"
    tree="$(tree_of_patch "$patch")"
    if git -C "$tree" apply --reverse --check "$patch" 2>/dev/null; then
      echo "patch $name: already in"
    else
      git -C "$tree" apply --check "$patch" ||
        fail "patches/cef/$name does not apply to $tree"
      git -C "$tree" apply "$patch"
      echo "patch $name: applied"
    fi
    cp "$patch" "$APPLIED/$name"
  done
  shopt -u nullglob
}

# The names of the patches in the checkout, as a JSON array.
applied_patches_json() {
  local patch list=""
  shopt -s nullglob
  for patch in "$APPLIED"/*.patch; do
    list+="${list:+, }\"$(basename "$patch")\""
  done
  shopt -u nullglob
  echo "[$list]"
}

build() {
  # Pinned to the commit too: automate-git.py changes with the branches.
  curl --fail --silent --show-error --location --output "$WORK/automate-git.py" \
    "https://raw.githubusercontent.com/chromiumembedded/cef/$CEF_COMMIT/tools/automate/automate-git.py"
  # automate-git.py fetches Chromium's dependencies only when the checkout is
  # new. One that failed partway is not new and never gets the rest, so the
  # build stops later at a missing gn. gclient writes this file once a sync
  # has finished.
  if [[ -d "$WORK/chromium/src" && ! -f "$WORK/chromium/.gclient_entries" ]]; then
    echo "the Chromium checkout in $WORK/chromium never finished, starting it again"
    rm -rf "$WORK/chromium"
  fi
  # ORBIT_CEF_GN_EXTRA adds to them for one build, such as
  # thin_lto_enable_cache=false on a Mac short of disk: the final link's
  # ThinLTO cache grows past 40GB before it is pruned.
  export GN_DEFINES="$GN_DEFINES_FOR_CODECS${ORBIT_CEF_GN_EXTRA:+ $ORBIT_CEF_GN_EXTRA}"
  export CEF_ARCHIVE_FORMAT=tar.bz2
  local automate=(
    python3 "$WORK/automate-git.py"
    --download-dir="$WORK"
    --branch="$CEF_BRANCH"
    --checkout="$CEF_COMMIT"
    --arm64-build
    --with-pgo-profiles
    --no-chromium-history
    --no-debug-build
    --minimal-distrib-only
    --no-distrib-docs
  )
  # In two runs, with our patches going in between: the first only fetches,
  # and the second only builds. CEF's own patches to Chromium go in as the
  # build starts, and ours touch none of the files those do. Without anything
  # new to check out automate-git.py builds only when asked to, so the build
  # is always asked for, which is also what continues one that stopped
  # partway.
  local fetch=(--no-build --no-distrib)
  [[ -z "${ORBIT_CEF_FORCE_UPDATE:-}" ]] || fetch+=(--force-update)
  "${automate[@]}" "${fetch[@]}"
  apply_patches
  "${automate[@]}" --no-update --force-build
  local args="$WORK/chromium/src/out/Release_GN_arm64/args.gn"
  grep -q 'proprietary_codecs *= *true' "$args" ||
    fail "$args does not have proprietary_codecs=true, the build used other settings"
  grep -q 'ffmpeg_branding *= *"Chrome"' "$args" ||
    fail "$args does not have ffmpeg_branding=Chrome, the build used other settings"
}

sha1_of() {
  if command -v shasum >/dev/null; then
    shasum -a 1 "$1" | cut -d' ' -f1
  else
    sha1sum "$1" | cut -d' ' -f1
  fi
}

# Does what cef-dll-sys does to a downloaded archive, so it takes this as one
# of its own. archive.json is what it checks the version against, and xtask
# reads the marker to tell which kind of CEF went into a bundle.
package() {
  local archive="$1" name extracted dest framework
  name="$(basename "$archive" .tar.bz2)"
  [[ "$name" == "cef_binary_$CEF_VERSION+"* ]] ||
    fail "$archive is not CEF $CEF_VERSION"

  dest="$OUTPUT/$CEF_VERSION/$LAYOUT"
  extracted="$(mktemp -d "${TMPDIR:-/tmp}/orbit-cef.XXXXXX")"
  tar -xjf "$archive" -C "$extracted"
  rm -rf "$dest"
  mkdir -p "$(dirname "$dest")"
  mv "$extracted/$name/Release" "$dest"
  for item in CMakeLists.txt cmake include libcef_dll CREDITS.html; do
    mv "$extracted/$name/$item" "$dest/"
  done
  rm -rf "$extracted"

  framework="$dest/Chromium Embedded Framework.framework"
  [[ -d "$framework" ]] || fail "$archive has no framework in Release"
  cat >"$dest/archive.json" <<JSON
{
  "type": "minimal",
  "name": "$name",
  "sha1": "$(sha1_of "$archive")"
}
JSON
  cat >"$framework/Resources/orbit-cef-build.json" <<JSON
{
  "cef_version": "$CEF_VERSION",
  "cef_commit": "$CEF_COMMIT",
  "proprietary_codecs": true,
  "ffmpeg_branding": "Chrome",
  "patches": $(applied_patches_json)
}
JSON

  echo
  echo "CEF with codecs is in $dest. To build the browser against it:"
  echo
  echo "  export CEF_PATH=\"$OUTPUT\""
  echo "  cargo run -p xtask -- release     # prints which CEF went in"
  echo
  echo "and to prove it, on the bundle that made:"
  echo
  echo "  python3 scripts/smoke_test.py --only codec-h264,codec-aac,codec-hevc,codec-h264-mse \\"
  echo "    --bundle \"target/release-bundle/Orbit Browser.app\""
}

check_version_matches_the_crate
if [[ "${1:-}" == --package ]]; then
  [[ -f "${2:-}" ]] || fail "--package needs the archive from a finished build"
  package "$2"
  exit 0
fi

check_machine
build
shopt -s nullglob
archives=("$WORK"/chromium/src/cef/binary_distrib/"cef_binary_$CEF_VERSION+"*_macosarm64_minimal.tar.bz2)
[[ ${#archives[@]} -eq 1 ]] ||
  fail "expected one minimal distribution in binary_distrib, found ${#archives[@]}"
package "${archives[0]}"
