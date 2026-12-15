# Command line and config file

On a desktop the [app](app.md) does all of this. This page is for headless servers, and for people who prefer a terminal.

## Commands

```bash
ibd run                        # start the daemon (or install the systemd unit, see install.md)
ibd invite                     # prints a code; send it to a friend over any chat
ibd join <code>                # accept a friend's invite, a group code or a machine code
ibd invite <nickname>          # optional: what you'll call them, instead of their own name
ibd join <code> <nickname>     # likewise, when accepting a friend's invite
```

They run `ibd join <code>` and you're friends, both ways. Friends show by the name they chose (`name` in their config); a nickname only changes it for you. `ibd friend remove` takes either. A code works once, within 24 hours, and only while your ibd is running.

- `ibd status`: what your daemon is doing; your machine's average speed (tok/s) and time to first token; the GPU's power draw now and how many watts each friend's running requests draw above your idle desktop. `--json` prints everything.
- `ibd friends`: who's available now, how often they're available, how reliable their schedule is, their token totals, and their machine's speed and time to first token.
- `ibd usage`: tokens and energy each friend used on your machine (with cost), average speed and time to first token per friend, what you used on theirs, today's energy against your budget, and your totals. Counts come from the model's own usage report when it gives one; otherwise they're estimated and marked `~`.

### Updates

- `ibd update`: which version runs here and whether a newer release is out.
- `ibd update --install`: install it. ibd waits for friends' running requests, swaps in the new programs and restarts in place. This only works for copies the installer put there; see [Updates](install.md#updates).
- `ibd --version` prints the version.

`[update]` in config.toml holds `check = true` (look about once a day) and `auto = false` (install by itself when no friend's request is running).

### Several machines

Run `ibd device link` on your first machine and `ibd join <code>` on the new one, before adding any friends there. Once it's joined, set it up from the app on any of your other machines (**Your machines → Set up**); no editing on the server is needed. `ibd device list` shows your machines; `ibd device remove <name>` (on the first machine) drops a lost one, and friends stop accepting it. See [the app guide](app.md#several-machines) for how machines work together.

## config.toml

Settings live in `~/.local/share/inferencebuddy/config.toml` (created on first run). The app edits the same file. To share your machine, add a `[runtime.<name>]` profile and set `owner.runtime` ([example](privacy.md#an-example-sandboxed-runtime)).

- `mode`:
  - `idle` (default): a desktop, shared while nobody uses it.
  - `always`: a server. The model is loaded at start and stays loaded.
  - `on_demand`: a server. The model loads when a request comes in, so the first one waits, and unloads after `unload_after_s` without requests (default 600). An on_demand machine loads once at start, to learn its model names and check its privacy setup, which friends see while it's unloaded.

  Servers don't need a desktop session.
- Budgets and sharing hours only keep friends out: your own machines can still use the model, and load it if needed.
- `idle_mode`: `input` (default: idle means no keyboard or mouse input) or `strict` (also wait until no app is keeping the screen awake). Games and video keep the screen awake, but so do some light background apps, so with `strict` sharing may rarely start.
- `gpu_busy_max`: don't load the model while the GPU is busier than this.
- `session_max_s`: the longest one request may run.
- When you come back: `keep_serving_s` keeps taking new requests for a while (0 = stop right away), then `finish_running_s` lets running requests continue before they're cut and the model is unloaded. Going idle again in the meantime carries on without reloading.
- `[[owner.schedule]]`: when you expect to be free; friends see it next to your real availability.
- `[energy]`: your electricity price, a daily or weekly budget (sharing stops for the day once it's used), sharing hours (e.g. off-peak only), and daily allowances per friend in kWh or tokens. Energy is the GPU's draw above your idle desktop, measured while the model is loaded, plus an optional `extra_watts` estimate for the CPU and RAM.
- Owner capacity (app: **Serving friends**): `max_concurrent` (requests running at once; empty follows the runtime's parallel slots), `max_queue` (requests allowed to wait), `queue_timeout_s`, `friend_max_concurrent` (one friend's share of the slots), and `own_preempts` (your own machines jump friends' queue). A full machine answers `busy` with a retry hint instead of looking offline.
- `[[energy.friends]]` entries can also set `max_concurrent`, `models` (an allow-list of ids or families) and `owe_limit_kwh` (pause this person when they have used that much more of your machine than you have used of theirs).
- Requester routing (app: **Choosing a machine**): `client.prefer` is `own`, `loaded`, `balanced`, `speed`, `cheap` or `even`; `client.max_concurrent` limits requests forwarded at once; `client.max_wait_s` is how long a cold machine may take to load; `client.sticky_sessions` and `sticky_ttl_s` keep conversations on one machine; `client.allow_substitution` is `off` or `family`. `client.daily_tokens` and `client.daily_kwh` stop sending work to the pool for the rest of the day. `[[client.rank]]` entries give a person a `weight` (higher wins) or `deny = true` to never route to them. These apply at the next restart.
