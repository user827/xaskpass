# Xaskpass
[![AUR version](https://img.shields.io/aur/version/xaskpass)](https://aur.archlinux.org/packages/xaskpass/)
[![Crate](https://img.shields.io/crates/v/xaskpass.svg)](https://crates.io/crates/xaskpass)

Xaskpass is a lightweight passphrase dialog for Wayland and X11 with extensive configuration
options that is implemented without relying on heavy GUI libraries. It aims to
be a successor to the similar but now old [x11-ssh-askpass] by preserving
its fast startup time while modernizing some features such as fonts. It also tries
to make sure the password stays in the memory for the shortest time.

[x11-ssh-askpass]: https://archlinux.org/packages/extra/x86_64/x11-ssh-askpass/

Light theme | Dark theme
:-------:|:-------:
![](res/light.png) | ![](res/dark.png)

The passphrase is typed into a text field by default. The other indicators
only show that something is typed, and the theme `Arc` is the look the dialog
had before:

Circle indicator | Classic indicator
:-------:|:-------:
![](res/circle.png) | ![](res/classic.png)

Strings/Disco | Arc theme with the Circle indicator
:-------:|:-------:
![](res/disco.png) | ![](res/arc.png)

The pictures are from a Wayland compositor which draws no frame around the
window. Elsewhere the window has the title bar and the borders of the desktop.

## Other passphrase dialogs

The other dialogs either bring a whole GUI toolkit with them or work with only
one of Wayland and X11:

Dialog | Drawn with | Wayland | X11 | Packages
:------|:-----------|:--------|:----|-------:
xaskpass | cairo and pango | yes | yes | 47
[x11-ssh-askpass] | Xt | through Xwayland | yes | 22
[wayprompt] | pixman and fcft | with the layer shell | no | 36
[lxqt-openssh-askpass] | Qt 6 | with qt6-wayland | yes | 163
[seahorse] | GTK 3 | yes | yes | 188
[ksshaskpass] | Qt 6 | with qt6-wayland | yes | 208

The packages are the dialog and everything it depends on in Arch Linux in
December 2026, counted with `pactree -su`. Seahorse is a key manager which has
a dialog in `/usr/lib/seahorse/ssh-askpass`.

[wayprompt]: https://git.sr.ht/~leon_plickat/wayprompt
[lxqt-openssh-askpass]: https://archlinux.org/packages/extra/x86_64/lxqt-openssh-askpass/
[seahorse]: https://archlinux.org/packages/extra/x86_64/seahorse/
[ksshaskpass]: https://archlinux.org/packages/extra/x86_64/ksshaskpass/

## Installation and building
In Arch Linux the easiest way to install is to use the [aur package](https://aur.archlinux.org/packages/xaskpass).

If the C libraries are already installed, cargo install can be used to install
in ~/.cargo/bin/xaskpass:
```sh
cargo install xaskpass
```

To build from the repository, use:
```sh
cargo build --release --locked
```

Make sure `rustc` is updated and you have the following C libraries installed:

* libxcb
* libxkbcommon
* libxkbcommon-x11
* clang
* cairo
* pango

For example in Arch Linux you can run:
```sh
pacman -S libxkbcommon libxkbcommon-x11 libxcb pango cairo clang
```

The dialog is built for both Wayland and X11. Wayland needs no library of its
own. To build for only one of them, name it as the only feature. Without `x11`
libxcb and libxkbcommon-x11 are not needed:
```sh
cargo build --release --locked --no-default-features --features wayland
```

## Setup
To make `ssh` or `sudo` use `xaskpass` set
`SSH_ASKPASS=/path/to/xaskpass` or `SUDO_ASKPASS` (and use `sudo -A`) respectively.

The hint `ssh` gives in `SSH_ASKPASS_PROMPT` is followed: with `confirm` the
dialog only asks yes or no, for example when a key added with `ssh-add -c` is
used, and with `none` it only shows a notification, for example when a security
key waits to be touched.

## Wayland and X11

The dialog is shown with a Wayland compositor when the environment tells about
one in `WAYLAND_DISPLAY`, and with an X server otherwise. The setting
`window_system` chooses one of them: with `'X11'` the dialog of a Wayland
session is shown through Xwayland.

Wayland does not let a program do everything X11 does:

* The keyboard cannot be grabbed and the window cannot be kept above the
  others. The other programs do not see the keys in any case.
* The window has a title bar only when the compositor draws one. GNOME, for
  example, does not. The dialog then has rounded corners and a border of its
  own, which `dialog.radius` and `dialog.border_width` set.

With Wayland the dialog is painted in the scale of the compositor, a fractional
one too. With X11 it is scaled by the X resource `Xft.dpi`, which the other
programs follow too: 96 is no scale and 144 makes everything one and a half
times as large. `dialog.scale` is used instead of `Xft.dpi` when it is set, and
with Wayland it scales the dialog on top of the scale of the compositor.

## Configuration

Xaskpass first tries to read configuration from `$XDG_CONFIG_HOME/xaskpass/xaskpass.toml`. If not found,
`$XDG_CONFIG_DIRS/xaskpass/xaskpass.toml` is tried.
A default configuration file with comments can be found [here](xaskpass.default.toml),
and `xaskpass --gen-config` prints it. A configuration file needs to have only
the settings it changes.

The colors and the shapes of the dialog come from a theme, which is `Light`,
`Dark` or `Arc`, the look the dialog had before it had themes. Every one of
them can still be set by itself:
```toml
[dialog]
theme = 'Dark'

# for every button
[dialog.button]
radius_x = 3
radius_y = 3
```

To make the startup time faster, for example, the font file used can be specified with
```toml
[dialog]
font_file = '/path/to/fonts/TTF/DejaVuSansMono.ttf'
```

## More help

See `xaskpass --help` and the comments in [the default configuration
file](xaskpass.default.toml).

## Development

You can create directory `pregen` to speed up `build.rs` by letting it save the
generated bindings there. They are then not generated again when the headers
they are made from change, only after the files are removed.

## License

Xaskpass is released under the [Apache License, Version 2.0](LICENCE).
