pkgname=itsmesamey.myvow
pkgver=0.1.0
epoch=1
pkgrel=5
pkgdesc='Qt audio bridge for Linux and Android'
arch=(x86_64)
url=https://github.com/ItsMeSamey/myvow
depends=(qt6-base qt6-svg libpulse libpipewire dbus systemd)
makedepends=(librsvg cargo cmake pkgconf)
options=(!debug !lto)
build() {
  cd "$startdir"
  unset CFLAGS CXXFLAGS RUSTFLAGS
  cargo build --locked --release -p airbridge-desktop
  mkdir -p "$srcdir/gui"
  cd "$srcdir/gui"
  qmake6 "$startdir/qt/myvow.pro"
  make
}
package() {
  cd "$startdir"
  install -Dm755 "$srcdir/gui/myvow" "$pkgdir/usr/bin/myvow"
  install -Dm755 target/release/airbridge-desktop "$pkgdir/usr/lib/myvow/airbridge-desktop"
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
  mkdir -p "$dest"
  cp -r crates/airbridge-core/vendor/notices "$dest/core"
  cp -r crates/airbridge-desktop/notices "$dest/desktop"
}
