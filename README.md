# PointKeys

A small, fast on-screen keyboard for **KDE Plasma on Wayland**, written in Rust.

**Website:** [dlnkd.com/pointkeys](https://dlnkd.com/pointkeys/), with a short guide for new users: what it needs, how to install it, and how to use it.

It works with a **mouse** or a **touch screen**, where you can type with two thumbs. It was designed for a mouse, and touch support is new, so feedback from touch screen users is welcome: please [open an issue](../../issues).

It was inspired by [vboard](https://github.com/archisman-panigrahi/vboard), but it is a separate program.

PointKeys was called **vboard-rs** until version 0.3.0. If you installed it under that name, install the new version the same way: it moves your settings and learned words, and removes the old files.

> **AI disclosure:** AI coding assistants (Claude and Codex) wrote the code in PointKeys. I designed and tested it.

![PointKeys typing "Can you play some music?" with a mouse: words are clicked from the suggestion strip when offered, and typed for a letter or two when not](docs/demo.gif)

## Features

- **Light on resources:** typically 20 to 25 MB of memory, a binary of about 4 MB, and no CPU use when idle. A larger keyboard or display scale needs more while it's showing: about 26 MB at 200%, and nearly 40 MB if you also make it very large. Turning off **Word suggestions** saves about 6 MB. Layouts that need another font use more memory, especially with large CJK fonts. It uses no GUI toolkit: it talks to Wayland directly and draws with tiny-skia and fontdue.
- **A floating panel** you can place anywhere. It stays on top, never takes focus from your app, and needs no window rules.
- **Two ways to send keys:**
  - When a text field has focus, text goes through KWin's **input method** (`zwp_input_method_v1`), if PointKeys is KWin's virtual keyboard (see [What the install does](#what-the-install-does)). This way it can type any character, whatever your layout.
  - Shortcuts (Ctrl, Alt or Super + a key), Enter, Backspace, Tab, Esc and the arrow keys are sent as **key presses**, like a real keyboard's. So is all typing in apps that don't support text input, such as games and XWayland apps. Key presses go through KWin's fake-input protocol, so no special permissions are needed. On other compositors they go through `/dev/uinput` instead.
- **Follows your system layout.** Key labels come from your current XKB keymap, and they change when you switch layouts in KDE. Dead keys and AltGr work. Layouts that need the extra key left of Z (`< >` on German and French keyboards) get it. Layouts that use right Alt as AltGr get an AltGr key.
- **Wide space bar.** Leaving out the right Ctrl and right Super keys makes more room for Space. ↑ is directly above ↓, with right Shift next to it. The resize grip is in the bottom-right corner and × is in the top-right corner.
- **Word suggestions,** ranked by how common the word is and by what you type. A suggestion keeps its place while you keep typing, so it doesn't move away from the pointer.
- **Next-word suggestions.** After a word and a space, it shows words that often come next, such as "to", "many" and "much" after "how". It also learns which words you type after which. If none of them is the word you want, start typing it: completions that often follow the previous word come first.
- Only dictionary words are learned, and only in text fields that tell PointKeys what kind of field they are and what text is in them, once that text shows the word. So nothing is learned in a password field, or in a terminal, where a password at a `sudo` or `ssh` prompt looks like any other text. That needs PointKeys to be KWin's virtual keyboard: without it, nothing is learned. Nothing is learned on the lock screen either, or with **Word suggestions** off. Turn off **Learn from my typing** in the tray menu for suggestions from the built-in dictionary only: nothing new is learned, and what was learned is kept but not used. **Forget learned words** clears it.
- **Themes:** dark, light, and **Match system theme**, which uses your KDE color scheme and changes with it.
- **A tray icon** (show or hide, settings, About). You can also bind `--toggle`, `--show`, `--hide` and `--quit` to keyboard shortcuts.

## Themes

The default is dark:

![PointKeys, default dark theme](docs/screenshot.png)

Choose another under **Theme** in the tray menu. **Match system theme** uses your KDE color scheme and changes when you switch schemes.

<table>
<tr>
<td><img src="docs/theme-light.png" alt="Light theme"><br>Light</td>
<td><img src="docs/theme-oxygen.png" alt="Match system theme with the Oxygen color scheme"><br>Match system theme: Oxygen</td>
</tr>
<tr>
<td><img src="docs/theme-oxygen-dark.png" alt="Match system theme with the Oxygen Dark color scheme"><br>Match system theme: Oxygen Dark</td>
<td><img src="docs/theme-everforest-dark.png" alt="Match system theme with the Everforest Dark color scheme"><br>Match system theme: Everforest Dark (a third-party scheme)</td>
</tr>
</table>

## How to use it

| To do this | Do this |
|---|---|
| Type a key | Tap it or left-click it. |
| Type a shifted character | Right-click the key, hold Shift with another finger, or arm Shift first. |
| Find special characters | Hold, arm or lock AltGr to see its characters on the keys. Add Shift to see more. On a German layout, AltGr shows @ on Q and € on E. |
| Use two fingers on a touch screen | Hold Ctrl with one finger. Tap A and then C with the other to select all and copy. Lift the finger on Ctrl to stop using it. |
| Use a modifier (Shift, Ctrl, Alt, AltGr, Super) | All modifiers work the same way. **Long-press** (half a second) or **right-click** it to arm it for the next key only: right-click Super, then click E, to send Super+E. Do it **again** to lock it (it shows a bright ring). Do it a third time, or click it, to turn it off. |
| Send a modifier on its own | Click it, as you would press the real key: clicking Super opens the launcher. If the modifier is armed or locked, a click turns it off instead. |
| Find the Super key | It shows the logo of your application launcher, as the panel does: Plasma's logo, or the one that your distribution or you chose for the launcher. If PointKeys can't find that logo, the key says Super. |
| Accept a suggestion | Click it. It types the rest of the word and a space. If you then type `.` `,` `!` `?` `;` or `:`, the space is removed: you get "hello." and not "hello .". |
| Keep typing after a correction | After choosing a correction such as `I'll` for `ill`, keep the pointer on the keyboard to use the next suggestion or replace the space with punctuation. In a Wayland text field, moving the pointer off the keyboard clears those suggestions and keeps the space, even if you move back without clicking. |
| Undo a misclick on the number row | The number row is right below the suggestions. If you hit a number or symbol key instead of a suggestion, press Backspace right after it: the suggestions come back, for the word you were typing or for the next word. |
| Accept a next word | After a word and a space, click one of the words in the strip. It types the word and a space, like a suggestion. Punctuation, Enter or Backspace clears the strip. |
| Move the keyboard | Drag the dotted grip (top right) or any empty space (the border and the gaps between keys), or drag anywhere with the middle mouse button. |
| Make it more or less see-through | Scroll over the dotted grip (top right): up for more solid, down for more see-through, 5% for each notch of the wheel. The keys go from 100% to 50% solid, and the background, which always lets a little through, fades with them. The letters stay solid. This needs a mouse or touchpad; without one, set `key_opacity` in the settings file, from `0.5` to `1`, while PointKeys isn't running. |
| Resize the keyboard | Drag the arrow grip in the bottom-right corner. The top-left corner stays in place, and the keys stay square. To resize freely, drag the grip with the right mouse button. |
| Hide the keyboard | Click `×` (top-right corner), use the tray icon, or run `pointkeys --toggle`. |
| Use another monitor | The keyboard opens on the monitor with the pointer, and can't be dragged to another one. Hide it, move the pointer to the other monitor, and show it again. |
| Change the theme | Open **Theme** in the tray menu: Dark (default), Light, or Match system theme (uses the colors of your KDE color scheme, and changes when you switch schemes). |
| Show the function row (F1–F12, Home, End, Del) | Turn on **Function row** in the tray menu (off by default). The other rows get smaller to make room. |
| Unlock the screen | Click **Virtual Keyboard** at the bottom left of the lock screen, or touch the password field: PointKeys opens below it. This needs PointKeys to be KWin's virtual keyboard. On Plasma 6.6 the button opens no on-screen keyboard at all (Plasma's own neither), so touch the password field there; the button works on Plasma 6.8. It doesn't appear on the login screen, which runs as a different user. |
| Open it when you select a text field | Turn on **Show when a text field is selected** in the tray menu (off by default). The keyboard opens when a text field gets focus and closes when you leave it. If you opened it yourself, it stays open. This needs PointKeys to be KWin's virtual keyboard, and works in apps that support Wayland text input (most KDE, Qt and GTK apps, and Firefox), not in X11 apps. |

**On a touch screen,** tap to click and slide a finger to drag. There is no right-click: to type a capital with one finger, long-press Shift, lift your finger, then tap the letter. With two thumbs, you can start the next tap before lifting the other thumb. While a finger rests on a key, another one can't hide, move or resize the keyboard by accident.

Settings are saved in `~/.config/pointkeys/config`: position, size, opacity, suggestions, learning, function row, showing when a text field is selected, theme, and whether the keyboard was showing. If it was showing when you logged out, it shows again at login. It always shows the first time it runs.

What it learns is saved in `~/.local/share/pointkeys` (or `$XDG_DATA_HOME/pointkeys`): words you type in `learned.txt`, and pairs of words in `learned_next.txt`.

If a monitor change leaves the keyboard off the screen, it moves back onto the screen, and gets smaller if needed.

## Installing

You need **KDE Plasma 6 in a Wayland session** (the default since Plasma 6.0). To check, open System Settings → About this System, or run `kinfo` in a terminal: **KDE Plasma Version** should start with 6, and **Graphics Platform** should say Wayland.

Tested on Fedora 45 (KDE Plasma Desktop), openSUSE Tumbleweed, Arch Linux, Kubuntu 26.04 and Bazzite (KDE, in Desktop Mode), and on the Steam Deck in desktop mode (SteamOS 3.9, with the touch screen), with Plasma 6.6 to 6.8. Other distributions with Plasma 6 on Wayland should work too. Plasma 5 (for example Kubuntu 24.04) is not supported.

### From a release (recommended)

This works on any x86_64 distribution with Plasma 6 on Wayland, including Arch, Bazzite and SteamOS, apart from musl-based ones such as Alpine. It needs no Rust and no root: everything goes in your home folder.

1. Download `pointkeys-0.5.11-x86_64-linux.tar.gz` from the [latest release](../../releases/latest). If there's a newer version, use its name in the commands below.
2. Unpack it, and run the installer in the unpacked folder:

```sh
cd ~/Downloads
tar xzf pointkeys-0.5.11-x86_64-linux.tar.gz
cd pointkeys-0.5.11-x86_64-linux
./install/install.sh   # installs to ~/.local; see "What the install does" below
```

The binary needs glibc 2.34 or newer, which every distribution with Plasma 6 has, except musl-based ones such as Alpine: [build from source](#from-source) there.

### Switching from a distribution package

If your distribution installed PointKeys, use its package manager for updates. If you also install a per-user copy, Plasma may show a single PointKeys entry while KWin still has the system copy selected. To switch to the per-user copy, open **System Settings → Keyboard → Virtual Keyboard**, select **None**, click **Apply**, then select **PointKeys** and click **Apply** again. Check **About** in the tray menu for the running version and confirm **Show when a text field is selected** is available.

### Updating a per-user install

Download and unpack the new release (or update your checkout), then run its `install.sh`. Your settings and learned words stay. **About** in the tray menu shows the version that is running, and `~/.local/bin/pointkeys --version` the one that is installed. If the installer couldn't confirm that the new version is running, log out and back in. If it couldn't set PointKeys as KWin's virtual keyboard, check **System Settings → Keyboard → Virtual Keyboard**, then run it again.

### From source

Building needs Rust 1.89 or newer, a C compiler (Rust uses it to link the program), `pkg-config` and the xkbcommon development package:

```sh
sudo dnf install git cargo pkgconf-pkg-config libxkbcommon-devel     # Fedora
sudo apt install git cargo pkg-config libxkbcommon-dev               # Ubuntu / Debian
sudo zypper install git cargo gcc pkgconf-pkg-config libxkbcommon-devel   # openSUSE
sudo pacman -S --needed git rust base-devel libxkbcommon            # Arch
```

Debian 13's packaged Rust (1.85) is too old. A newer one is in `trixie-backports`, or you can install Rust with [rustup](https://rustup.rs).

Then run `./install/install.sh` in the source folder. It builds the program first.

### What the install does

`install.sh` copies the program and its word lists to `~/.local`, and installs `pointkeys.desktop`, which asks KWin for its fake-input protocol. It doesn't change your keyboard layout or how your real keyboard types.

KWin has one **virtual keyboard** slot (System Settings → Keyboard → Virtual Keyboard). On-screen keyboards use it, and so do input methods such as Fcitx5 and IBus. PointKeys works best in that slot, but it doesn't need it:

- **If the slot is empty** (None), still has your distribution's default, or already has PointKeys, `install.sh` puts PointKeys there. KWin then starts PointKeys when you log in and restarts it if it crashes. After **Quit** in the tray menu or `pointkeys --quit`, it stays closed until you start it again, from the application menu or with `pointkeys --show`, or log in again.
  - When you open PointKeys after **Quit**, it asks KWin to start it again by briefly changing the virtual keyboard setting, then restoring it. If a restart is interrupted, open PointKeys again. If the tray option **Show when a text field is selected** stays unavailable, select PointKeys again in **System Settings → Keyboard → Virtual Keyboard** and log out and back in.
- **If you chose something else for the slot**, such as Fcitx5 or Maliit, `install.sh` leaves it alone. PointKeys then starts at login from `~/.config/autostart` and types everything as key presses.
- To keep the slot free even when it's empty, run `./install/install.sh --no-input-method`.

What you lose without the slot: PointKeys can't tell a password field from any other, so it doesn't learn from your typing at all. It also can't tell when you move to another text field, so a suggestion can carry over from the last one, it can't open by itself when you select a text field, and it can't appear on the lock screen (your distribution's own on-screen keyboard can, if it's in the slot). Everything else works the same.

You can change this later in System Settings → Keyboard → Virtual Keyboard: choose PointKeys to put it in the slot, or choose something else to give the slot back. If you give it back, run `install.sh` again so that PointKeys still starts at login.

#### Only if key presses don't work

If KWin doesn't give PointKeys its fake-input protocol (on another compositor, for example), PointKeys uses `/dev/uinput`, which needs a udev rule. PointKeys shows a notification when this is the case: letters still type, but Enter, Backspace, Tab, Esc, the arrow keys and shortcuts don't. Install the rule with:

```sh
sudo ./install/install.sh --system   # lets your user use /dev/uinput
```

The keys work right away, without logging out.

### Arch Linux package (optional)

The release works on Arch too. If you'd rather have pacman track the files, `packaging/arch/` has a PKGBUILD that builds the latest release and installs it system-wide:

```sh
sudo pacman -S --needed git base-devel
git clone https://github.com/dlnkd/pointkeys
cd pointkeys/packaging/arch
makepkg -si
```

Then choose PointKeys in System Settings → Keyboard → Virtual Keyboard. To remove it, run `sudo pacman -R pointkeys`.

### Uninstalling

```sh
./install/install.sh --uninstall                # stops and removes PointKeys; empties the virtual keyboard slot if PointKeys was in it
sudo ./install/install.sh --system --uninstall  # removes the uinput rule, if you installed it
```

Your settings and learned words are kept. To remove them too, delete `~/.config/pointkeys` and `~/.local/share/pointkeys`.

## Layout of the code

| File | What it does |
|---|---|
| `src/main.rs` | Command-line options; passes commands to a running instance; starts the app |
| `src/app.rs` | Wayland setup, pointer input, moving and resizing, key repeat, drawing. Passes the output of `typing.rs` to `sink.rs` |
| `src/sink.rs` | Decides where output goes: the input method when a text field has focus, key presses otherwise. Includes the fallbacks for apps that silently drop or ignore input-method requests |
| `src/typing.rs` | Decides what a click types: modifiers, Caps Lock, the current and previous word, accepted suggestions, and what gets learned. It has no Wayland code, so it can be tested directly |
| `src/keymap.rs` | The current XKB keymap: key labels, which keystrokes type a character, dead keys, and whether the layout needs the extra key left of Z |
| `src/layout.rs` | The key grid: the optional function row and the other rows, with the extra key and AltGr when needed; 15 units wide. Also where each key, suggestion and grip is on the panel, and the sizes for resizing |
| `src/modifiers.rs` | Armed and locked modifiers (changed by long-press or right-click) |
| `src/predict.rs` | Word suggestions ranked by frequency, next-word suggestions, and learning |
| `src/render.rs` | Rounded rectangles, icons, glyph cache |
| `src/theme.rs` | The dark and light colors, and the Match system theme option, made from the KDE color scheme. If a scheme puts keys too close to the panel color or makes text hard to read, it adjusts them |
| `src/keys.rs` | Sends key presses through KWin's fake-input protocol, or through `uinput.rs` if KWin doesn't offer it |
| `src/uinput.rs` | Virtual keyboard device through `/dev/uinput`. If it can't be opened, it tries again when a key needs it |
| `src/tray.rs` | Tray icon and menu; About dialog (with kdialog) |
| `src/kde.rs` | Follows KDE's keyboard layout, light or dark setting, and color scheme; sends notifications; has KWin start a copy that was started by hand; finds the launcher's logo for the Super key |
| `src/ipc.rs` | Socket that makes sure only one copy runs, and handles `--toggle`, `--show`, `--hide`, `--quit` |
| `src/config.rs` | Settings file |
| `data/words.txt` | Word list with frequencies, for suggestions |
| `data/next.txt` | Up to five common next words for each word |
| `tools/build_next.py` | Builds `data/next.txt` from Tatoeba's English sentences |
| `packaging/arch/` | PKGBUILD for Arch Linux (system-wide install with pacman) |
| `install/` | `install.sh` (installs and registers with KWin), the optional uinput udev rule, and `package.sh` (builds the release tarball) |

`pointkeys --render-png FILE [dark|light|system-colors] [typed-word]` draws the keyboard with default settings to a PNG file. `docs/screenshot.png` was made with `--render-png docs/screenshot.png dark hel`, and the `docs/theme-*.png` images the same way with `light` or `system-colors` (with that color scheme active).

`cargo test` types every character through real XKB layouts and checks the result: US, US-International, German (with and without dead keys), French, Swedish, Russian, and setups with more than one layout, each with Caps Lock on and off. It also checks which layouts get the extra key left of Z. Finally, it simulates clicks through `src/typing.rs` on real layouts: Shift and Shift lock, Caps Lock, Ctrl shortcuts, AltGr, Backspace, dead keys, suggestions, next words, and what gets learned.

The tests need the XKB layout data and libX11's compose tables, which a desktop with Plasma already has (on Debian and Ubuntu: `xkb-data` and `libx11-data`).

`python3 tests/smoke.py` clicks and touches the built program (`cargo build --release` first) on a small simulated Wayland display, and checks the text, key presses and learned words that come out. The simulated text fields can report late or in steps, as Firefox does. It needs no desktop and uses a temporary home folder.

`python3 tests/restart.py` checks interrupted and simultaneous launches, changes to the selected keyboard and failed writes. Add `--kconfig` to use the installed KDE 6 configuration tools inside temporary profiles.

`bash tests/installer.sh` tests `install/install.sh` in a temporary home folder, with stand-ins for KDE's config tools, so it doesn't change your desktop. It covers a first install, an upgrade, uninstalling, a slot that holds the distribution's default or another input method, `--no-input-method`, a custom `XDG_DATA_HOME`, and a binary that doesn't run or doesn't build.

GitHub Actions runs the tests on Rust 1.89 (the minimum) and on stable, with Clippy, `cargo fmt --check` and the installer tests (`.github/workflows/ci.yml`).

## Credits

- `data/words.txt` comes from [FrequencyWords](https://github.com/hermitdave/FrequencyWords) by Hermit Dave (the English 50k list, made from OpenSubtitles). It is licensed **[CC BY-SA 4.0](https://creativecommons.org/licenses/by-sa/4.0/)**. It was filtered against the Hunspell en_US dictionary, and common contractions were added. Slurs were taken out, so they're never suggested or learned. You can still type them.
- `data/next.txt` was made from the English sentences of [Tatoeba](https://tatoeba.org), licensed **[CC BY 2.0 FR](https://creativecommons.org/licenses/by/2.0/fr/deed.en)**. It lists the words that most often come after each word. Proper nouns were left out (Tatoeba uses "Tom" and "Mary" in many sentences), except days, months and languages. `tools/build_next.py` rebuilds it from the [download](https://tatoeba.org/en/downloads).
- Inspired by [vboard](https://github.com/archisman-panigrahi/vboard) by mdev588 and Archisman Panigrahi. No code from it is used.

## License

The code is licensed under the [MIT License](LICENSE). The data files keep their own licenses: `data/words.txt` is [CC BY-SA 4.0](https://creativecommons.org/licenses/by-sa/4.0/) and `data/next.txt` is [CC BY 2.0 FR](https://creativecommons.org/licenses/by/2.0/fr/deed.en) (see Credits).
