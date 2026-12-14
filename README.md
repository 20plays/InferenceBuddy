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

Early development. The daemon (`ibd/`) has been tested as two instances on one PC with a fake model server: requests stream over iroh, strangers are refused, and the session limit and "owner came back" stop work. Not yet tested: real KDE idle detection, a real model, and two separate PCs. See DESIGN.md.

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

`scripts/mock-openai.py` is a fake model server for testing without loading a real model.
