pkgname=itsmesamey.myvow
pkgver=0.1.0
epoch=1
pkgrel=19
pkgdesc='Qt audio bridge for Linux and Android'
arch=(x86_64)
url=https://github.com/ItsMeSamey/myvow
# Original MyVow is MIT; bundled codec and artwork notices also apply.
license=('MIT AND Apache-2.0 AND BSD-3-Clause AND IJG')
depends=(qt6-base qt6-svg libpulse libpipewire dbus systemd 'opus>=1.5' 'glibc>=2.36')
makedepends=(librsvg cargo cmake pkgconf python binutils)
options=(!debug !lto)
# Read exact data lines, never execute the dependency lock.
_ui_lock="${startdir:-$PWD}/ui.lock"
[[ -f "$_ui_lock" && ! -L "$_ui_lock" && $(stat -c %s "$_ui_lock") == 128 ]] || return 1
mapfile -t _ui_lines < "$_ui_lock" || return 1
[[ ${#_ui_lines[@]} == 2 && ${_ui_lines[0]} =~ ^_ui_commit=([a-f0-9]{40})$ ]] || return 1
_ui_commit="${BASH_REMATCH[1]}"
[[ ${_ui_lines[1]} =~ ^_ui_sha256=([a-f0-9]{64})$ ]] || return 1
_ui_sha256="${BASH_REMATCH[1]}"
printf '_ui_commit=%s\n_ui_sha256=%s\n' "$_ui_commit" "$_ui_sha256" | cmp -s - "$_ui_lock" || return 1
unset _ui_lock _ui_lines
_stage_lock="${startdir:-$PWD}/ui.stage.lock"
[[ -f "$_stage_lock" && ! -L "$_stage_lock" && $(stat -c %s "$_stage_lock") == 169 ]] || return 1
mapfile -t _stage_lines < "$_stage_lock" || return 1
[[ ${#_stage_lines[@]} == 2 && ${_stage_lines[0]} =~ ^_ui_helper_sha256=([a-f0-9]{64})$ ]] || return 1
_ui_helper_sha256="${BASH_REMATCH[1]}"
[[ ${_stage_lines[1]} =~ ^_ui_selection_sha256=([a-f0-9]{64})$ ]] || return 1
_ui_selection_sha256="${BASH_REMATCH[1]}"
printf '_ui_helper_sha256=%s\n_ui_selection_sha256=%s\n' "$_ui_helper_sha256" "$_ui_selection_sha256" | cmp -s - "$_stage_lock" || return 1
unset _stage_lock _stage_lines _ui_selection_sha256
_ui_archive="smallthingz-ui-$_ui_commit.tar.gz"
_ui_helper="smallthingz-stage-$_ui_helper_sha256.py"
source=("$_ui_archive::https://codeload.github.com/SmallThingz/ui/tar.gz/$_ui_commit"
        "$_ui_helper::https://raw.githubusercontent.com/SmallThingz/ui/$_ui_commit/scripts/stage_ui.py")
sha256sums=("$_ui_sha256" "$_ui_helper_sha256")
noextract=("$_ui_archive" "$_ui_helper")

stage_desktop_ui() {
  python3 -I -B scripts/stage_ui_bootstrap.py \
    --archive "$srcdir/$_ui_archive" --helper "$srcdir/$_ui_helper" \
    --cache "$srcdir/ui-cache" --policy archive-manifest-v1 --namespace myvow-native-theme-v1
}
build() {
  cd "$startdir"
  local shared_ui
  shared_ui=$(stage_desktop_ui) || return 1
  unset CFLAGS CXXFLAGS RUSTFLAGS
  # opus_packet_has_lbrr requires Opus 1.5 or newer; reject missing build ABI.
  pkg-config --atleast-version=1.5 opus || return 1
  # Desktop release only: ThinLTO and one codegen unit can reduce duplicated
  # generic code across the Rust dependency graph while retaining speed
  # optimization and real panic recovery. Android's profile is unchanged.
  # Pack relative relocations only in the final executable; glibc 2.36+
  # supplies the GLIBC_ABI_DT_RELR loader contract.
  CARGO_PROFILE_RELEASE_LTO=thin CARGO_PROFILE_RELEASE_CODEGEN_UNITS=1 \
    CARGO_PROFILE_RELEASE_OPT_LEVEL=3 CARGO_PROFILE_RELEASE_PANIC=unwind \
    cargo rustc --locked --release -p airbridge-desktop --bin myvow -- \
      -C link-arg=-Wl,-z,pack-relative-relocs || return 1
  # Do not silently accept bundled/incorrect linkage when building Arch.
  local needed
  needed=$(readelf -dW target/release/myvow) || return 1
  grep -F '[libopus.so.0]' <<<"$needed" >/dev/null || return 1
  grep -F '[libdbus-1.so.3]' <<<"$needed" >/dev/null || return 1
  grep -F '(RELR)' <<<"$needed" >/dev/null || {
      printf 'MyVow final executable is missing packed relative relocations.\n' >&2
      return 1
  }
  readelf -VW target/release/myvow | grep -F 'GLIBC_ABI_DT_RELR' >/dev/null || {
      printf 'MyVow final executable is missing the glibc RELR loader contract.\n' >&2
      return 1
  }
  mkdir -p "$srcdir/gui"
  cd "$srcdir/gui"
  qmake6 "$startdir/qt/myvow.pro" "VOW_UI_ROOT=$shared_ui"
  make
}
package() {
  cd "$startdir"
  install -Dm755 target/release/myvow "$pkgdir/usr/bin/myvow"
  install -Dm644 "$srcdir/gui/libmyvow-ui.so" "$pkgdir/usr/lib/myvow/libmyvow-ui.so"
  install -Dm644 packaging/myvow.service "$pkgdir/usr/lib/systemd/user/myvow.service"
  install -Dm644 packaging/myvow-window.service "$pkgdir/usr/lib/systemd/user/myvow-window.service"
  install -Dm644 packaging/myvow.desktop "$pkgdir/usr/share/applications/myvow.desktop"
  install -Dm644 qt/myvow.svg "$pkgdir/usr/share/icons/hicolor/scalable/apps/myvow.svg"
  local size
  for size in 16 22 24 32 48 64 96 128 256 512; do
    local icons="$pkgdir/usr/share/icons/hicolor/${size}x${size}/apps"
    mkdir -p "$icons"
    rsvg-convert -w "$size" -h "$size" qt/myvow.svg -o "$icons/myvow.png"
  done
  local dest="$pkgdir/usr/share/licenses/$pkgname"
  local shared_ui
  shared_ui=$(stage_desktop_ui) || return 1
  mkdir -p "$dest"
  if [[ "${MY_LOCAL_PACKAGE:-0}" != 1 ]]; then
      install -Dm644 LICENSE "$dest/LICENSE"
  fi
  install -Dm644 "$shared_ui/qt/include/smallthingz/LICENSE-myted" "$dest/native-ui-MyTed-MIT"
  install -Dm644 "$shared_ui/qt/licenses/MyVid-MIT.txt" "$dest/native-ui-MyVid-MIT"
  cp -r crates/airbridge-core/vendor/notices "$dest/core"
  cp -r crates/airbridge-desktop/notices "$dest/desktop"
  # Bundled public notices must be readable regardless of checkout umask.
  find "$dest/core" "$dest/desktop" -type d -exec chmod 755 {} +
  find "$dest/core" "$dest/desktop" -type f -exec chmod 644 {} +
  if [[ "${MY_LOCAL_PACKAGE:-0}" == 1 && -n "${MY_LOCAL_NOTICE_DIR:-}" ]]; then
      python3 packaging/local_notice_store.py \
          --stage-root "$pkgdir" --notice-root "$pkgdir/usr/share/licenses/$pkgname" \
          --external "$MY_LOCAL_NOTICE_DIR" --package "$pkgname" \
          --exclude-root "$srcdir" --exclude-root "$HOME/.tmp" --exclude-root "$PWD/.tmp" || return 1
  fi
}
