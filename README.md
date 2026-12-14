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

Early development. The daemon (`ibd/`) has been tested as two instances on one PC with a fake model server. Tested so far:
- requests stream over iroh, and strangers are refused;
- the session limit and the "owner came back" stop work;
- the model sandbox, swap-off and the debugger check work.

- RustingStrata with the real model inside the sandbox: loads, answers through a friend, and unloads cleanly.

Not yet tested: real KDE idle detection and two separate PCs. See DESIGN.md.

## Using the daemon

```bash
cargo install --path ibd
ibd id                         # your id: send it to a friend
ibd friend add sam <sams-id>   # applies immediately, no restart needed
```

Edit `~/.local/share/inferencebuddy/config.toml` (created on first run). To share your machine, add a `[runtime.<name>]` profile and set `owner.runtime`. Settings worth knowing:

- `idle_mode`: `input` (default: idle means no keyboard or mouse input) or `strict` (also wait until no app is keeping the screen awake; games and video do that, but so do some light background apps, so sharing may rarely start).
- `gpu_busy_max`: don't load the model while the GPU is busier than this.
- `session_max_s`: the longest one request may run.
- When you come back: `keep_serving_s` keeps taking new requests for a while (0 = stop right away), then `finish_running_s` lets running requests continue before they're cut and the model is unloaded. Going idle again in the meantime carries on without reloading.
- `[[owner.schedule]]`: when you expect to be free; friends see it next to your real availability.
- `[energy]`: your electricity price, a daily or weekly budget (sharing stops for the day once it's used), sharing hours (e.g. off-peak only), and daily allowances per friend in kWh or tokens. Energy is the GPU's draw above your idle desktop, measured while the model is loaded, plus an optional `extra_watts` estimate for the CPU and RAM.

Run it in the background (starts with your desktop session):

```bash
mkdir -p ~/.config/systemd/user && cp contrib/systemd/ibd.service ~/.config/systemd/user/
systemctl --user daemon-reload && systemctl --user enable --now ibd
```

Point any OpenAI client at `http://127.0.0.1:11500/v1`. `GET /v1/models` lists models your available friends serve, and a request goes to a friend serving the model it names.

Each daemon tells its friends when its availability changes (and every minute), so requests only go to friends who said they're available.

- `ibd status`: what your daemon is doing.
- `ibd friends`: who's available now, how often they're available, how reliable their schedule is, and their token totals.
- `ibd usage`: tokens and energy each friend used on your machine (with cost), what you used on theirs, today's energy against your budget, and your totals. Counts come from the model's own usage report when it gives one; otherwise they're estimated and marked `~`.

## Privacy

ibd keeps prompts as private as software on someone else's computer can.

**On the machine running the model:**
- **ibd never writes prompts or replies anywhere.** It logs only who sent a request and how many tokens it used, it discards the model's own output, its memory is never swapped to disk, and other programs can't read it.
- **The model is locked down** (Landlock) when ibd starts it:
  - It can't write files, apart from a private folder in RAM that's deleted at unload. So no logs, saved chats, prompt caches or crash dumps reach the disk.
  - It can't open network connections, send UDP (DNS included), or talk to other programs, apart from listening on its own port.
  - Its memory is never swapped to disk.
  - With `api_key_env` set, its API needs a fresh random key every time it starts, so web pages and other users can't use it.
- **ibd checks every 2 seconds that no debugger (gdb, strace) is attached to the model.** If one is, it cuts all requests, unloads the model, stops sharing until it's restarted, and tells friends. They see the warning for 30 days.

**On the machine sending the prompt:** before a request leaves, ibd strips fields that identify you (`user`, `metadata`, `safety_identifier`, `prompt_cache_key`, `store`).

**Choosing whom to trust:**
- `ibd friends` shows each friend's privacy report, e.g. `managed, sandboxed, no swap, ptrace restricted, api key, no debugger`.
- `client.require` in your config lists the checks a friend's machine must pass to get your prompts. It's empty by default, so your prompts go to any available friend until you set it.

**The limit:** the report comes from the owner's own copy of ibd. These protections stop accidents, other software and casual looking. They can't stop an owner who deliberately sets out to read prompts, for example as root or with a modified ibd, because the model has to see the prompt in plain text to answer it. Only share prompts with friends you'd trust with them. DESIGN.md lists what each check does and doesn't cover.

For a sandboxed runtime, list the folders it needs to read (the start script's own folder is included). This profile has been tested with RustingStrata 1.8.2 inside the sandbox:

```toml
[runtime.rusting]
name = "Qwen4-35B-A3B (RustingStrata)"
start = ["~/AI/qwen4-gsq-rco/run-rusting.sh"]
env = { PORT = "18090" }
endpoint = "http://127.0.0.1:18090"
ready_timeout_s = 300
post_start = [{ method = "POST", path = "/v1/vram", body = '{"reserve_mib":2048}' }]
refuse_if_running = ["rustingstrata"]
read = ["~/AI/rustingstrata", "~/.cache/rusting_strata"]
api_key_env = "STRATA_API_KEY"
```

In the sandbox, RustingStrata can't update its own usage stats file (`~/.local/share/rusting_strata/usage.json`) or check for updates; both are harmless. If your start command is an interpreter such as `python3`, give its full path: anything found through a PATH folder in your home isn't readable in the sandbox.

`scripts/mock-openai.py` is a fake model server for testing without loading a real model.
