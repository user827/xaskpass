# Maintainer: routakone <19749055+routakone@users.noreply.github.com>

pkgname=xaskpass
pkgdesc="A lightweight passphrase dialog for Wayland and X11"
url="https://github.com/routakone/xaskpass.git"
# Taken from the checkout. With no pkgver() makepkg leaves this file alone
pkgver=$(git describe | sed 's/^v//;s/\([^-]*-g\)/r\1/;s/-/./g')
pkgrel=1
arch=('x86_64')
license=('Apache-2.0')
makedepends=('git' 'cargo' 'clang' 'mold')
depends=(libxcb pango cairo libxkbcommon libxkbcommon-x11 fontconfig glib2)
source=("$pkgname::git+file://$PWD#commit=$(git rev-parse HEAD)?signed")
sha256sums=(SKIP)
validpgpkeys=(D47AF080A89B17BA083053B68DFE60B7327D52D6) # routakone
options=(!lto !debug)

_release=dev

prepare() {
  cd "$pkgname"
  export RUSTUP_TOOLCHAIN=stable
  #force update for 'rustup' package users (not necessary for 'rust' package users)
  pacman -Qo $(which cargo) | grep -q rustup && rustup update
  cargo fetch --locked --target  "$CARCH-unknown-linux-gnu"
}

build() {
  cd "$pkgname"
  [ -d manout ] || mkdir manout
  export RUSTUP_TOOLCHAIN=stable
  export XASKPASS_BUILDDIR=manout
  mold -run cargo build --profile=$_release --locked --target-dir target --frozen
}

check() {
  cd "$pkgname"
  export RUSTUP_TOOLCHAIN=stable
  mold -run cargo test --profile=$_release --locked --target-dir target --frozen
}

package() {
  cd "$pkgname"
  local outdir=manout
  local _builddir=release
  if [ "$_release" = dev ]; then
      _builddir=debug
  fi
  install -D -m755 target/$_builddir/xaskpass "$pkgdir"/usr/bin/xaskpass
  install -D -m644 xaskpass.default.toml "$pkgdir/etc/xdg/xaskpass/xaskpass.default.toml"
  install -D -m644 "$outdir"/xaskpass.man "$pkgdir/usr/share/man/man1/xaskpass.1"
}
