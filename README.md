<div align="center">

<img src="docs/brand/logo.svg" width="96" alt="InferenceBuddy logo">

# InferenceBuddy

**Your friends' GPUs, while they're not using them.**

Share your AI machine with friends while you're away, and use theirs when you need it.<br>
Private by design. No accounts and no subscription.

[More screenshots](docs/screenshots.md) · [Docs](docs/README.md)

![InferenceBuddy's home screen](docs/screenshots/home.png)

</div>

## Why

A good GPU sits idle most of the day, and so do your friends' GPUs. InferenceBuddy pools them: while you're at work, a friend runs a model on your machine, and tonight you run one on theirs. Everyone gets more AI than their own hardware could give them.

## How it works

1. **Install the app.** It runs a small background service that notices when you step away from your computer.
2. **Pick a model.** Choose a model file and test it with one click. InferenceBuddy loads it while you're away and unloads it when you're back, so your games and work come first.
3. **Add friends.** Send someone a code in any chat. Or start a group: everyone who joins becomes friends with everyone else.
4. **Use the pool.** Chat in the app, or point any OpenAI-compatible program at it. Requests go to whichever machine is free.

## What's in it

**Prompts stay private.**
The model runs locked down: it can't write files, can't reach the network, never swaps to disk (on Windows it may use the page file), and is checked for debuggers every two seconds. If a machine is caught being watched, every friend is told and stops using it. [How privacy works →](docs/privacy.md)

**You're in charge of your electricity.**
Set a daily or weekly energy budget, sharing hours for when power is cheap, and limits for each friend. The app shows what sharing costs you.

**Groups, not just friends.**
Start a group for your Discord server or LAN crew. One code joins everyone, anyone can share it, and removing someone makes a new code. Each group has its own page: everyone's machines, models and speed, and what the group has served together in tokens and kWh.

**All your machines.**
Add your home server or second PC with a step-by-step guide. Your own machines use each other freely, before anyone else's, and you set up and update a server from your desktop: no files to edit.

**Know who's using what.**
See who's on your machine right now, how much each friend used this week, and how fast each machine in your pool answers. Click anyone for their tokens and energy served and used, their machines' specs, and an hour-by-hour availability history.

**Works with your tools.**
Your pool is an OpenAI-compatible API on your own computer, so the apps you already use work with it. [Details →](docs/openai-api.md)

## Get started

InferenceBuddy is in early development and runs on Linux (KDE first).

```bash
curl -fsSL https://github.com/20plays/InferenceBuddy/releases/latest/download/install.sh | sh
```

Open **InferenceBuddy** from your app menu, and it walks you through the rest. It runs on x86_64 and ARM64 Linux, needs no root, and updates itself. Running a headless server? Add `-s -- --server` ([details](docs/install.md#on-a-headless-server)). Prefer building it yourself? [From source →](docs/install.md#building-from-source)

Using Nix? The repo is a flake ([details](docs/install.md#with-nix)):

```bash
nix run github:20plays/InferenceBuddy                   # opens the app
nix profile install github:20plays/InferenceBuddy       # installs `inferencebuddy` and `ibd`
nix profile install github:20plays/InferenceBuddy#ibd   # on a server: ibd only, no GUI libraries
```

## Docs

- [Installing](docs/install.md)
- [Using the app](docs/app.md)
- [Privacy](docs/privacy.md)
- [Using your pool from other programs](docs/openai-api.md)
- [Command line and config file](docs/command-line.md)
- [Status and testing](docs/testing.md)
- [Design](DESIGN.md)

## Coming later

- **Credits**: earn credits for the compute you share, and spend them on compute you use.
- **Public pools**: grow past friend groups into larger, community-run pools.
