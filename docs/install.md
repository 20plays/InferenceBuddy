# Installing

InferenceBuddy has two parts:

- **`inferencebuddy`**: the app window. This is how you use InferenceBuddy on a desktop.
- **`ibd`**: the background service that does the sharing. The app starts and manages it for you.

## On a desktop

```bash
cargo install --path ibapp     # installs `inferencebuddy`
cargo install --path ibd       # installs `ibd`, which the app runs
cp contrib/inferencebuddy.desktop ~/.local/share/applications/
```

Open InferenceBuddy from your app menu. You never need to edit files or run ibd commands:

- When the app opens, it starts ibd if it isn't running, as a systemd user service. Under Settings it can also start ibd when you log in.
- If you installed an ibd unit by hand, the app uses it and leaves it as it is.
- Closing the window doesn't stop ibd, so sharing carries on.

See [the app guide](app.md) for what each page does.

## On a headless server

Servers don't need the app. A plain `cargo build` builds only ibd, so servers never pull in the GUI toolkit.

```bash
cargo install --path ibd
mkdir -p ~/.config/systemd/user && cp contrib/systemd/ibd.service ~/.config/systemd/user/
systemctl --user daemon-reload && systemctl --user enable --now ibd
loginctl enable-linger         # once, so it runs without anyone logged in
```

Then make the server one of your machines: in the app on your desktop, go to **Your machines → Make a machine code**, and run `ibd join <code>` on the server. Manage it over SSH with the [command line](command-line.md). Managing your other machines from the app is planned next.

Without a systemd user session, ibd can't keep the model out of swap and won't share (its status says so).

## Without the app on a desktop

Install ibd and the systemd unit as above (skip `enable-linger`), so it starts with your desktop session. Then follow the [command line guide](command-line.md).

## Testing without a real model

`scripts/mock-openai.py` is a fake model server, for trying things out without loading a real model.
