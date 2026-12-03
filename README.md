# Xaskpass
[![AUR version](https://img.shields.io/aur/version/xaskpass)](https://aur.archlinux.org/packages/xaskpass/)
[![Crate](https://img.shields.io/crates/v/xaskpass.svg)](https://crates.io/crates/xaskpass)

Xaskpass is a lightweight passphrase dialog for Wayland and X11. `ssh`, `sudo`
and `git` ask for a passphrase with it when they have no terminal to ask in. It
is drawn with cairo and pango without a GUI toolkit, so it starts fast and
brings few packages with it.

Light theme | Dark theme
:-------:|:-------:
![](res/light.png) | ![](res/dark.png)

## Features

* Shown with a Wayland compositor or with an X server, in the scale of the
  desktop, a fractional one too.
* The themes `Light` and `Dark`, and every color and shape of them can be set.
* The passphrase is typed into a text field, where the `abc` button shows it
  for editing. Two other indicators only show that something is typed.
* The clipboard is pasted with a button or with Ctrl+V, and the primary
  selection with the middle button of the mouse.
* A warning when Caps Lock is on.
* The questions and the notifications of `ssh`, which it tells about in
  `SSH_ASKPASS_PROMPT`: the dialog asks only yes or no when a key added with
  `ssh-add -c` is used, and tells when a security key waits to be touched.
* The passphrase is kept in memory which is locked out of the swap and wiped
  after use, and the process leaves no core dump.

## Quick start

In Arch Linux install the [aur package](https://aur.archlinux.org/packages/xaskpass).
Elsewhere see [Building](#building).

To see the dialog, run it with a label. It prints what is typed:
```sh
xaskpass 'Type something:'
```

Then tell the programs to use it, for example in `~/.profile`:
```sh
export SSH_ASKPASS=/usr/bin/xaskpass
export SSH_ASKPASS_REQUIRE=prefer
export SUDO_ASKPASS=/usr/bin/xaskpass
```

* `ssh` and `ssh-add` ask in the terminal when they have one. With
  `SSH_ASKPASS_REQUIRE=prefer` they use the dialog there too.
* `git` asks for the username and the password of a remote with `SSH_ASKPASS`
  when neither `GIT_ASKPASS` nor `core.askPass` is set.
* `sudo` uses the dialog when it is run as `sudo -A`.

## Other passphrase dialogs

Xaskpass aims to be a successor to the old [x11-ssh-askpass]: it keeps the fast
startup and adds Wayland, the fonts of the desktop and themes. The other
dialogs either bring a whole GUI toolkit with them or work with only one of
Wayland and X11:

Dialog | Drawn with | Wayland | X11 | Packages | Starts in
:------|:-----------|:--------|:----|-------:|-------:
xaskpass | cairo and pango | yes | yes | 47 | 16 ms
[x11-ssh-askpass] | Xt | through Xwayland | yes | 22 | 3 ms
[wayprompt] | pixman and fcft | with the layer shell | no | 36 |
[lxqt-openssh-askpass] | Qt 6 | with qt6-wayland | yes | 163 | 58 ms
[seahorse] | GTK 3 | yes | yes | 188 | 54 ms
[ksshaskpass] | Qt 6 | with qt6-wayland | yes | 208 | 55 ms

The packages are the dialog and everything it depends on in Arch Linux in
December 2026, counted with `pactree -su`. Seahorse is a key manager which has
a dialog in `/usr/lib/seahorse/ssh-askpass`.

The time is from the start of the program until its window is mapped with X11:
the median of 30 starts with a headless X server on a Ryzen 5 7600. Wayprompt
was not measured. With `font_file` set xaskpass starts in 7 ms. With a headless
Wayland compositor the first frame of xaskpass came in 20 ms, or 12 ms with
`font_file`, and the ones of the GTK and Qt dialogs in 80 to 120 ms.

[x11-ssh-askpass]: https://archlinux.org/packages/extra/x86_64/x11-ssh-askpass/
[wayprompt]: https://git.sr.ht/~leon_plickat/wayprompt
[lxqt-openssh-askpass]: https://archlinux.org/packages/extra/x86_64/lxqt-openssh-askpass/
[seahorse]: https://archlinux.org/packages/extra/x86_64/seahorse/
[ksshaskpass]: https://archlinux.org/packages/extra/x86_64/ksshaskpass/

## Indicators and themes

The indicators `Circle` and `Classic` do not tell how long the passphrase is.
The text field can show strings of its own instead of dots, like the dancers of
`Disco`. The theme `Arc` is the look the dialog had before it had themes:

Circle indicator | Classic indicator
:-------:|:-------:
![](res/circle.png) | ![](res/classic.png)

Strings/Disco | Arc theme with the Circle indicator
:-------:|:-------:
![](res/disco.png) | ![](res/arc.png)

They are chosen in the configuration file:
```toml
[dialog]
theme = 'Arc'

[dialog.indicator]
type = 'Circle'
```

The pictures are from a Wayland compositor which draws no frame around the
window. Elsewhere the window has the title bar and the borders of the desktop.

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

## Building

If the C libraries are already installed, cargo install can be used to install
in ~/.cargo/bin/xaskpass:
```sh
cargo install xaskpass
```

To build from the repository, use:
```sh
cargo build --release --locked
```

Make sure `rustc` is updated and you have `clang` and the following C libraries
installed:

* libxcb
* libxkbcommon
* libxkbcommon-x11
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

## Development

You can create directory `pregen` to speed up `build.rs` by letting it save the
generated bindings there. They are then not generated again when the headers
they are made from change, only after the files are removed.

## License

Xaskpass is released under the [Apache License, Version 2.0](LICENCE).
