# Installing

InferenceBuddy runs on Linux (x86_64 and ARM64, for example a DGX Spark), on Windows 10 and 11, and on Apple silicon Macs. It has two parts:

- **`inferencebuddy`**: the app window. This is how you use InferenceBuddy on a desktop.
- **`ibd`**: the background service that does the sharing. The app starts and manages it for you.

## On Windows

Download the installer from the [website](https://inferencebuddy.us.to/) or the [latest release](https://github.com/20plays/InferenceBuddy/releases/latest) (`InferenceBuddy-<version>-x86_64-windows-setup.exe`). It installs for your user only, with one Windows prompt to allow the model's sandbox, and updates itself like the Linux version. Start at login is on by default; it runs in the background without a window, and you can turn it off in Settings or in Task Manager.

To share a model, open **Model shop**, or **Model & schedule** for a model file you already have: the app finds `.gguf` files in your user folder, **Browse** picks one from any drive, and **Install llama.cpp** gets the program that runs it.

Windows shares with friends only if what it writes to disk can't be read later. That means **Device encryption** (or BitLocker) is on for the system drive, or the page file and hibernation are both off. If it isn't so, Home says what to turn on. You can still use friends' machines, and run models for yourself with other programs.

## On a Mac

Apple silicon only (M1 or newer). The same command as on Linux works in Terminal:

```bash
curl -fsSL https://github.com/20plays/InferenceBuddy/releases/latest/download/install.sh | sh
```

It puts the programs in `~/.local/lib/inferencebuddy` and makes `~/Applications/InferenceBuddy.app`, so you can open it from Launchpad or Spotlight. To start it at login, use Settings in the app. Updates work the same way. To remove it, run the same command with `-s -- --uninstall`.

A Mac shares with friends only if the system shows it is safe to: swap is encrypted, and System Integrity Protection is on with Developer Tools security off (see [the macOS port](macos-port.md)). If a check fails, the app says which, and the Mac can still run models for you and use friends' machines.

**Installing for someone else:** open Terminal (Spotlight, type "Terminal"), paste the command above, press Return. The app opens by itself when it finishes. Nothing is downloaded through a browser, so macOS shows no "unidentified developer" warning. If something goes wrong, ask them to send the `.log` files in `~/Library/Application Support/inferencebuddy`.

## On a desktop (Linux)

```bash
curl -fsSL https://github.com/20plays/InferenceBuddy/releases/latest/download/install.sh | sh
```

Then open **InferenceBuddy** from your app menu. It walks you through the rest, and you never need to edit files or run ibd commands.

What the installer does, without root:

- It downloads the newest release for your processor and checks it against the release's checksums.
- It puts both programs in `~/.local/lib/inferencebuddy`, linked from `~/.local/bin`, and adds InferenceBuddy to your app menu.
- It writes `install.json` beside them, which lets InferenceBuddy update itself (see [Updates](#updates)).

When the app opens, it starts ibd if it isn't running, as a systemd user service. Under Settings it can also start ibd when you log in. If you installed an ibd unit by hand, the app uses it and leaves it as it is. Closing the window doesn't stop ibd, so sharing carries on.

The app needs fontconfig, which every desktop has. See [the app guide](app.md) for what each page does.

## On a headless server

```bash
curl -fsSL https://github.com/20plays/InferenceBuddy/releases/latest/download/install.sh | sh -s -- --server
loginctl enable-linger         # once, so it runs without anyone logged in
```

This installs only ibd, with no GUI libraries, and starts it as a systemd user service.

You always start from the app on a desktop, never from the server: the server only needs the install command above. Then make the server one of your machines. In the app on your desktop, go to **Your machines → Add a machine**, and run `ibd join <code>` on the server. After that you set it up from the desktop with **Set up**, including its updates.

Without a systemd user session, ibd can't keep the model out of swap and won't share (its status says so).

## Updates

ibd looks for a new release about once a day, and the app shows a banner when one is out.

- **Update now** downloads the release, waits for friends' requests on that machine to finish, and restarts ibd into it. On a desktop, the app then asks you to restart it too.
- **Your machines** shows which version each machine runs. An **Update** button appears next to any machine behind the newest release, so you update your server from your desktop.
- **Settings → Updates** can install updates by themselves (off by default), or stop looking for them. While you're changing another machine, these settings are for that machine.
- From a terminal: `ibd update` checks, and `ibd update --install` installs.

ibd only installs a release whose `latest.json` is signed with the InferenceBuddy release key, which is built into ibd, and only files whose checksums that signed file lists. Nobody can point it at other files, including your own machines when they ask for an update. It keeps the previous programs beside the new ones as `*.previous`.

The first time, machines installed before updates existed (0.1.0 or earlier, or built from source) have to be updated where they run. Run the installer again there.

Only copies installed by the installer update themselves. A copy built from source shows the banner, with a note that you update it the way you installed it.

## Removing it

```bash
curl -fsSL https://github.com/20plays/InferenceBuddy/releases/latest/download/install.sh | sh -s -- --uninstall
```

This removes the programs and the service, and keeps your data (friends, settings, history) in `~/.local/share/inferencebuddy`.

## Building from source

You need a recent Rust toolchain and the fontconfig development files (`libfontconfig1-dev` on Debian and Ubuntu).

```bash
cargo install --path ibapp     # installs `inferencebuddy`
cargo install --path ibd       # installs `ibd`, which the app runs
cp contrib/inferencebuddy.desktop ~/.local/share/applications/
```

On a server, `cargo install --path ibd` alone is enough. A plain `cargo build` builds only ibd, so servers never pull in the GUI toolkit. The [systemd unit](../contrib/systemd/ibd.service) shows how to run it. A source build doesn't update itself. Update it with `git pull` and the same commands.

## With Nix

The repo is a flake, for x86_64 and ARM64 Linux.

```bash
nix run github:20plays/InferenceBuddy                   # opens the app
nix profile install github:20plays/InferenceBuddy       # installs `inferencebuddy` and `ibd`
nix profile install github:20plays/InferenceBuddy#ibd   # on a server: ibd only, no GUI libraries
```

These install the programs from the release named in `flake.nix`, checked against its checksums, so there's nothing to compile. To build them from source instead, use `#source` (both programs) or `#ibd-source` (ibd only).

The app finds ibd beside it and starts it as a systemd user service, as usual. Like a source build, it doesn't update itself. Update it with `nix profile upgrade`, then run `systemctl --user stop ibd` and open the app: it points the service at the new ibd and starts it.

`nix develop` gives a shell with everything `cargo build --workspace` needs.

## Without the app on a desktop

Install with `--server`, or build ibd as above. Then follow the [command line guide](command-line.md).

## Testing without a real model

`scripts/mock-openai.py` is a fake model server, for trying things out without loading a real model.

## Publishing a release (maintainers)

1. Bump `version` under `[workspace.package]` in `Cargo.toml` and commit.
2. Run `git tag -a v0.2.0 -m "One line on what changed"` and `git push origin v0.2.0`.
3. The [release workflow](../.github/workflows/release.yml) builds both programs for x86_64 and aarch64 on Ubuntu 22.04, so they run on older distributions. It signs `latest.json` with the `IBD_RELEASE_KEY` secret and publishes the release together with `install.sh`.
4. Update the `release` block in `flake.nix`: the new version, and the Linux lines of the release's `SHA256SUMS`. Until then, Nix keeps installing the previous release.
5. The key's public half is `ibd/release-key.pub`. Keep the private key backed up: without it, installed copies can't be told about new releases.
