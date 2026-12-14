# InferenceBuddy

Share idle PC compute with friends so you can all run AI models.

## How it works

- **Idle agent**: you install a small agent that watches whether your computer has been idle for a set amount of time (you pick how long).
- **Load on idle**: once the machine is idle, an AI model is loaded onto it and it becomes available for inference.
- **Friends and pools**: friends add each other, or join a shared pool, so they can use each other's computers whenever those computers are available. This spreads the AI compute across everyone's machines.
- **Availability view**: friends can see which computers are available right now and how often each one has been available in the past (uptime history).
- **Expected schedules**: owners can post the times they *think* their computer will be on. These schedules show up in the same view as the machine's real availability history, so people can compare the two.

## Maybe later

- **Credits**: a credit system, such as earning credits for compute you share and spending them on compute you use.
- **Public network**: grow past friend groups into a large public pool. This is not planned yet.

## Status

Early development. The daemon (`ibd/`) has been tested as several instances on one PC with a fake model server. Tested so far:
- requests stream over iroh, and strangers are refused;
- the session limit and the "owner came back" stop work;
- the model sandbox, swap-off and the debugger check work;
- snooping reports reach friends, survive the owner deleting their record, and reach a friend who was offline at the time through another friend;
- invites: pairing both ways, a used or expired code refused; linking a second machine, which friends learn about by themselves and which gets the friend list; removing a machine, which friends then refuse;
- own machines: served without allowances, kept out of the sharing totals, and still served when the energy budget has run out for friends;
- on_demand: loads at the first request (2 s with the fake server), unloads when quiet; always: loads at start;
- a debugger on one of someone's machines blocks all their machines, even after they remove that machine;
- groups, with four daemons (three people, one with two machines): joining by code, everyone becoming friends, the group reaching the second machine, removal reaching the removed person, and the old code refused afterwards;
- the app window, in a virtual display: it starts ibd itself and ibd keeps running when it closes; every page in dark and light against running daemons, chat streaming, the model editor and model test, pause/resume, invite and machine codes, Copy, saving settings (a bad number is refused), and removing a machine with a confirm step; friend removal reaches your other machines and the friend is refused;
- RustingStrata with the real model inside the sandbox: loads, answers through a friend at the same speed as without ibd, saves its expert profile, and unloads cleanly.

Not yet tested: real KDE idle detection and two separate PCs. See DESIGN.md.

## Using the daemon

```bash
cargo install --path ibd
ibd run                        # start the daemon (or install the systemd unit)
ibd invite sam                 # prints a code; send it to Sam over any chat
```

Sam runs `ibd join <code> <what Sam calls you>` and you're friends, both ways. A code works once, within 24 hours, and only while your ibd is running.

**Several machines.** Friends are people: someone with a gaming PC and a home server is one friend with two machines. Your first machine holds the key that signs your list of machines. To add another, run `ibd device link` on the first machine and `ibd join <code>` on the new one, before adding any friends there. Your friends learn about the new machine by themselves, and the new machine gets your friend list. Your machines keep their friend lists in sync. They use each other with no allowances or budgets, ahead of friends' machines, and that use isn't counted as sharing. `ibd device list` shows your machines; `ibd device remove <name>` (on the first machine) drops a lost one, and friends stop accepting it. If you lose the first machine itself, you start over as a new person and invite your friends again.

Edit `~/.local/share/inferencebuddy/config.toml` (created on first run). To share your machine, add a `[runtime.<name>]` profile and set `owner.runtime`. Settings worth knowing:

- `mode`: `idle` (default: a desktop, shared while nobody uses it), `always` (a server: the model is loaded at start and stays loaded), or `on_demand` (a server: the model loads when a request comes in, so the first one waits, and unloads after `unload_after_s` without requests, default 600). Servers don't need a desktop session. An on_demand machine loads once at start, to learn its model names and check its privacy setup, which friends see while it's unloaded.
- Budgets and sharing hours only keep friends out: your own machines can still use the model, and load it if needed.
- `idle_mode`: `input` (default: idle means no keyboard or mouse input) or `strict` (also wait until no app is keeping the screen awake; games and video do that, but so do some light background apps, so sharing may rarely start).
- `gpu_busy_max`: don't load the model while the GPU is busier than this.
- `session_max_s`: the longest one request may run.
- When you come back: `keep_serving_s` keeps taking new requests for a while (0 = stop right away), then `finish_running_s` lets running requests continue before they're cut and the model is unloaded. Going idle again in the meantime carries on without reloading.
- `[[owner.schedule]]`: when you expect to be free; friends see it next to your real availability.
- `[energy]`: your electricity price, a daily or weekly budget (sharing stops for the day once it's used), sharing hours (e.g. off-peak only), and daily allowances per friend in kWh or tokens. Energy is the GPU's draw above your idle desktop, measured while the model is loaded, plus an optional `extra_watts` estimate for the CPU and RAM.

With the app, you don't need this: it installs and starts the service itself (and leaves a unit you installed by hand as it is). Without the app, run it in the background (starts with your desktop session):

```bash
mkdir -p ~/.config/systemd/user && cp contrib/systemd/ibd.service ~/.config/systemd/user/
systemctl --user daemon-reload && systemctl --user enable --now ibd
```

On a server, also run `loginctl enable-linger` once, so the service runs without anyone logged in. Without a systemd user session, ibd can't keep the model out of swap and won't share (its status says so).

## The app window

```bash
cargo install --path ibapp     # installs `inferencebuddy`
cp contrib/inferencebuddy.desktop ~/.local/share/applications/
```

`inferencebuddy` is how you use InferenceBuddy on a desktop; you never need to edit files or run ibd commands. When it opens it starts ibd if it isn't running (as a systemd user service, which it can also enable at login). Closing the window doesn't stop ibd.

- **Home**: whether your machine is sharing (pause and resume), friends' power draw, speed, energy today against your budget, who's using it now, and your pool of machines.
- **Chat**: ask a model in your pool. Nothing is saved.
- **People**: invite a friend or paste a code you got; groups (create one, share its code, remove people, leave); friends, with per-friend daily limits.
- **Your machines**: add a machine with a code, remove one.
- **Usage**: energy over the last week, and who used how much on whose machine.
- **Model & schedule**: set up the model this machine shares: pick a GGUF file for llama.cpp's `llama-server`, give your own start command, or point at a server that's already running. Test it before sharing. Then when to share (while you're away, always, or when asked) and when you expect to be free.
- **Settings**: your name, electricity price and budgets, sharing hours, and the background service (log, restart, stop, start at login).

Settings are saved into config.toml, keeping its comments. Budgets, hours, pause and your name apply at once; the model and mode apply when ibd restarts, which the app offers to do.

Headless machines don't need the app: run ibd as a service and use the CLI over SSH (`ibd status`, `ibd join <code>`). A plain `cargo build` builds only ibd, so servers never pull in the GUI toolkit. Managing your other machines from the app is planned next.

**Groups.** In the app, People → Create group, then send the group's code to anyone. Everyone who joins becomes friends with everyone else in it, and anyone in the group can share the code or remove someone (which makes a new code).

## Using it from other programs

Point any OpenAI client at `http://127.0.0.1:11500/v1`. `GET /v1/models` lists models your available friends serve, and a request goes to a friend serving the model it names.

Each daemon tells its friends when its availability changes (and every minute), so requests only go to friends who said they're available.

- `ibd status`: what your daemon is doing; your machine's average speed (tok/s) and time to first token; the GPU's power draw now and how many watts each friend's running requests draw above your idle desktop. `--json` prints everything.
- `ibd friends`: who's available now, how often they're available, how reliable their schedule is, their token totals, and their machine's speed and time to first token.
- `ibd usage`: tokens and energy each friend used on your machine (with cost), average speed and time to first token per friend, what you used on theirs, today's energy against your budget, and your totals. Counts come from the model's own usage report when it gives one; otherwise they're estimated and marked `~`.

## Privacy

ibd keeps prompts as private as software on someone else's computer can.

**On the machine running the model:**
- **ibd never writes prompts or replies anywhere.** It logs only who sent a request and how many tokens it used, it discards the model's own output, its memory is never swapped to disk, and other programs can't read it.
- **The model is locked down** (Landlock) when ibd starts it:
  - It can't create files on disk. It may write to a private folder in RAM that's deleted at unload, to the GPU driver's shader caches, and to existing files the owner lists (friends see that list). So no logs, saved chats, prompt caches or crash dumps reach the disk.
  - It can't open network connections, send UDP (DNS included), or talk to other programs, apart from listening on its own port.
  - Its memory is never swapped to disk.
  - With `api_key_env` set, its API needs a fresh random key every time it starts, so web pages and other users can't use it.
- **ibd checks every 2 seconds that no debugger (gdb, strace) is attached to the model.** If one is, it cuts all requests, unloads the model and stops sharing until it's restarted. It also tells every friend right away:
  - Each friend gets a desktop notification and keeps its own copy of the report for 30 days, so deleting the owner's record or restarting ibd doesn't clear it.
  - Each friend passes the report on, so friends who were offline at the time hear about it too ("reported by …").
  - For those 30 days, no friend sends prompts to that machine, and the machine itself doesn't load the model to share.

**On the machine sending the prompt:** before a request leaves, ibd strips fields that identify you (`user`, `metadata`, `safety_identifier`, `prompt_cache_key`, `store`).

**Everyone gets the same setup.** There are six checks: `managed`, `sandboxed`, `no_swap`, `ptrace_restricted`, `api_key` and `no_debugger`. Every machine must pass all of them. That can't be turned off:
- Prompts only go to friends whose machines pass every check.
- A machine that doesn't pass them all won't share. Its status says what's missing, e.g. `not sharing: lacks api_key`.
- `ibd friends` shows each friend's report, e.g. `managed, sandboxed, no swap, ptrace restricted, api key, no debugger`, and the files their model may update.

**The limit:** the report comes from the owner's own copy of ibd. These protections stop accidents, other software and casual looking. They can't stop an owner who deliberately sets out to read prompts, for example as root or with a modified ibd, because the model has to see the prompt in plain text to answer it. Only share prompts with friends you'd trust with them. DESIGN.md lists what each check does and doesn't cover.

For a sandboxed runtime, list the folders it needs to read (the start script's own folder is included) and any existing files it needs to update. This profile has been tested with RustingStrata 1.8.2 inside the sandbox:

```toml
[runtime.rusting]
name = "Qwen4-35B-A3B (RustingStrata)"
start = ["~/AI/qwen4-gsq-rco/run-rusting.sh"]
env = { PORT = "18090" }
endpoint = "http://127.0.0.1:18090"
ready_timeout_s = 300
post_start = [{ method = "POST", path = "/v1/vram", body = '{"reserve_mib":2048}' }]
refuse_if_running = ["rustingstrata"]
read = ["~/AI/rustingstrata"]
write = ["~/.cache/rusting_strata/profile-qwen4exp-40x256-912.f32"]
api_key_env = "STRATA_API_KEY"
```

`write` lets RustingStrata save its expert profile when it unloads: it learns which parts of the model get used most and keeps those in VRAM next time. Without it, the model runs from a profile that never improves. The file holds usage counts per expert, not text, and RustingStrata rewrites it in place. Only existing files can be listed, and the model may only rewrite them, not create anything next to them. A listed folder fails the `sandboxed` check. The file is named after the model's architecture; for a new model, run it once outside ibd to create the file.

The GPU driver's shader caches (`~/.cache/mesa_shader_cache`, `radv_builtin_shaders`, `nvidia`, `~/.nv`) are always writable in the sandbox. They hold compiled GPU programs only, and recompiling them at every load slowed answers down. Measured on an RX 9070 XT over 7 requests of 400 tokens, the sandboxed model decoded as fast as the unsandboxed one: 91–97 tok/s vs 81–97 tok/s, and through ibd and a friend 39.9 s in total vs 36.9 s run directly.

In the sandbox, RustingStrata can't update its own usage stats file (`~/.local/share/rusting_strata/usage.json`) or check for updates; both are harmless. If your start command is an interpreter such as `python3`, give its full path: anything found through a PATH folder in your home isn't readable in the sandbox.

`scripts/mock-openai.py` is a fake model server for testing without loading a real model.
