# InferenceBuddy design

Status: draft from the first brainstorm (2026-12-13). Nothing here is built yet.

## Goals

- Friends share their idle PCs to run AI models for each other.
- Owners stay in control of their own machine: when it runs, for how long, and how much electricity it uses.
- Prompts stay private, as far as the software can make them.
- The network never splits into islands. Anyone can reach anyone they're allowed to reach, whichever servers they use.
- It starts as a native Linux desktop app (KDE first), sized for friend groups, and can grow into a public network later without a rewrite.

## Core idea: keys are identity, coordinators are optional

The network splits when a server owns your identity, your address or your data. InferenceBuddy gives none of these to a server.

| Concern | Where it lives |
|---|---|
| Identity | An Ed25519 keypair made on first run. Your ID is the public key. |
| Addressing | iroh: dial a peer by its key. Direct QUIC through NAT when possible, otherwise through any iroh relay. |
| Friend list | Local. Friends are added by exchanging keys (QR code or invite link). |
| Availability history and schedules | Recorded and signed by each machine, served to friends on request. |
| Pools and discovery | Optional coordinators (directories). A machine can register with several at once. |

So a coordinator is a convenience, not a dependency. Friends who already know each other's keys can talk with no coordinator at all. Because identities are keys, the same PC looks the same in every coordinator it uses.

Later, for a public network: community-run coordinators for public pools, and possibly key-based discovery that needs no directory (e.g. a DHT, or pkarr, which iroh already supports).

## Components

1. **`ibd` daemon**: a Rust systemd user service. It runs whether or not the window is open. It handles idle detection, runtime start/stop, iroh networking, history, limits and the privacy checks.
2. **Desktop app** (`ibapp/`, binary `inferencebuddy`): a native GUI built with **Slint** (winit + femtovg, no Qt). It is only a window on the daemon: it polls ibd's local `/ib/` HTTP routes every 2 s and calls them for actions (settings, invites and joins, machines, friends, groups, and model profiles: `/ib/runtimes`, `/ib/runtime/save|delete|test`). When ibd doesn't answer, the app starts it: with the default home and systemd it writes and starts the `ibd.service` user unit (and can enable it at login); otherwise it starts `ibd --home … run` in the background, logging to `ibd.log`. Closing the window leaves ibd running. The chat page streams from ibd's `/v1` and keeps the conversation only in memory. The look: Inter and Lucide icons (both bundled, OFL and ISC), a dark and a light theme following the system. ibd accepts `/ib/` requests only over loopback, with a local Host and no Origin (no web pages, no DNS rebinding), and carrying the secret from `control.token` (mode 0600 in ibd's home), so other accounts on the machine can't control it. The CLI and the app read that file. Headless machines run ibd alone and are managed with the CLI; the app showing and configuring your other machines over the own-machine link is the next step, then a tray icon.
3. **`ib-coordinator`** (optional): a small directory service for pools and presence. Anyone can host one.
4. **Client side**: the same daemon also acts as the requester. It exposes a local OpenAI-compatible endpoint (e.g. `127.0.0.1:11500/v1`), so any existing tool can send work to the pool.

## Idle detection (KDE/Wayland)

- The idle timer comes from KWin through `ext-idle-notify-v1`, with `org.freedesktop.ScreenSaver` or KIdleTime as a fallback.
- Don't count the machine as idle while something blocks idleness: a game or video holding an idle inhibitor, a fullscreen app, or the GPU already busy above a threshold.
- **When the owner comes back**, stop taking new requests at once. Running requests get a short grace period (owner-set, default ~10 s), then the runtime is stopped and its VRAM freed. Requesters are told the session ended because the owner came back, not because of an error.

## Runtimes are pluggable

A runtime is described by a profile, not by code. The first profile wraps an existing launch script:

```toml
[runtime.rusting]
name        = "Qwen4-35B-A3B (RustingStrata)"
start       = ["~/AI/qwen4-gsq-rco/run-rusting.sh"]
model       = "qwen4-35b"               # the id the server expects; default: what it lists at /v1/models
env         = { PORT = "18080" }
api         = "openai"                  # OpenAI-compatible HTTP
endpoint    = "http://127.0.0.1:18080"
ready_probe = "GET /v1/models"
ready_timeout_s = 300
post_start  = [{ method = "POST", path = "/v1/vram", body = '{"reserve_mib":2048}' }]
stop        = "SIGTERM"
stop_timeout_s = 15
```

The daemon starts the command, waits for the probe to succeed, runs the post-start hooks, and then advertises the model. It stops the process when the owner comes back or a limit is reached. Built-in model download and setup can come later as another kind of profile.

## Energy and limits (the owner's side)

People with expensive electricity get to say exactly how much their machine gives away.

- **Per-session limit**: maximum minutes or tokens per request session.
- **Daily or weekly budget**: total GPU-hours, or estimated kWh.
- **Hours**: only run during certain hours (e.g. off-peak tariff windows), on top of being idle.
- **Per-friend caps**: different limits for different friends or pools.
- **Power measurement**: read GPU power from `hwmon` (`power1_average` on amdgpu) while serving. Combined with the owner's price per kWh, this gives a real figure for "this session cost about $0.04".

Built so far: GPU power from amdgpu `hwmon`, measured above the idle-desktop baseline taken just before loading; energy while requests run is split between them and charged to those friends, the rest is standby. Daily and weekly budgets, sharing hours, per-friend daily allowances (kWh or tokens), price and cost. Only the GPU is measured; `extra_watts` is a manual estimate for the rest of the system.

### Credits, reframed

Credits start as an **energy ledger**, not a currency:

- Each pair of friends keeps a running record of how much energy each side used on the other's machine, signed by both sides. No global ledger is needed.
- The app shows it plainly, e.g. "Sam has used 1.2 kWh of yours; you've used 0.3 kWh of Sam's".
- Owners can make this a rule, e.g. "pause a friend once they're more than X kWh ahead". (Not built yet: each side already knows both numbers, since owners report energy back to the friend who used it.)

A global credit system only matters for a public network, and it brings back the question of who runs the ledger. That's deferred.

## Prompt privacy

Be honest about the limit: **software can't fully hide prompts from someone who has root on the machine doing the work.** Without confidential-computing hardware (CPU and GPU TEEs, which consumer GPUs don't have), the owner can always read memory. So the goal is (a) nobody else can snoop, (b) an honest owner's machine doesn't keep or leak anything by accident, and (c) requesters can see the setup and choose whom to trust.

### Built (2026-12-13)

**Transport.** iroh QUIC is end-to-end encrypted straight to the owner's daemon. Relays only ever see ciphertext.

**ibd (both sides):**
- Never logs or stores prompt or reply text. Logs and history keep only metadata: who, when, token counts, energy.
- Is non-dumpable (`PR_SET_DUMPABLE=0`), so only root can read its memory.
- Runs with `MemorySwapMax=0`: set in the systemd unit, or by re-running itself in a `systemd-run --scope` when started by hand.
- Zeroes its copy of each request body after sending it. Buffers inside hyper and serde aren't covered.

**Requester side.** Before a request leaves, ibd strips `user`, `metadata`, `store`, `safety_identifier` and `prompt_cache_key`.

**The model process (managed profiles).** ibd starts it as `systemd-run --user --scope -p MemorySwapMax=0 -- ibd __sandbox-exec SPEC -- <start command>`. `__sandbox-exec` sets `RLIMIT_CORE=0` and applies a Landlock ruleset (ABI 10, best effort) to the whole process tree:
- Reads: system folders, the start program's folder, `cwd`, and the profile's `read` list.
- Writes: a private folder in `$XDG_RUNTIME_DIR` (RAM), set as `TMPDIR` and deleted at unload; the GPU driver's shader caches, if they exist (compiled GPU programs; without them every load recompiles mid-answer, which cost roughly a quarter of decode speed); and the existing files in the profile's `write` list, which may only be rewritten (WriteFile and Truncate on the file itself), so nothing new can be created on disk. Existing device nodes in `/dev` can be written and ioctl'd, for the GPU, but nothing can be created there, so nothing is left in `/dev/shm`. A process may write its own `/proc` entries (e.g. `oom_score_adj`).
- Network: no TCP connect, no UDP, no connecting to pathname unix sockets (D-Bus, X11, Wayland), no signals or abstract sockets outside the sandbox. TCP bind is allowed only on the endpoint's port.
- Output is discarded.
- `api_key_env` gives the runtime a fresh random API key at every start, and ibd sends it as a bearer token.
- Unload kills the whole process group and deletes the private folder.

**Why Landlock and not bubblewrap.** A process in a user namespace can be read by any of the owner's programs: the owner holds CAP_SYS_PTRACE in that namespace. We tested this; `/proc/<pid>/mem` of a process inside bwrap was readable from an unrelated shell. A plain child process stays covered by Yama (`ptrace_scope=1`, ancestors only). Landlock needs no namespace, so it keeps that protection.

**Debugger check.** While the model is loaded, ibd checks `TracerPid` for every process in its group every 2 s. If anything is attached:
- all requests are cut and the model is unloaded;
- sharing stays off until ibd restarts;
- the time is kept in `privacy.json` for 30 days and sent to friends at once (a status change pushes presence);
- for 30 days the machine doesn't load the model to share.

**Snooping reports.** Each friend keeps its own copy of a report in `snoop-reports.json` for 30 days and judges the owner by that copy, so deleting `privacy.json` or restarting doesn't clear it. A new report raises a desktop notification (`notify-send`). Each daemon passes on the reports it heard first-hand (`Info.snoop_reports`); a friend who was offline hears it from someone else and shows "reported by …". Reports are only kept about one's own friends, and relayed reports aren't relayed again.

**Privacy report.** The report (`Info.privacy`, `privacy::Posture`) is sent with presence. It includes the files the model may update. Every machine must pass all six checks (`managed`, `sandboxed`, `no_swap`, `ptrace_restricted`, `api_key`, `no_debugger`): requesters only send prompts to machines that do, and an owner that doesn't won't share. The exception is `no_swap` on Windows: it is reported ("may use the page file") but not required, because a program there can't keep itself out of the page file and few PCs have encrypted drives. This isn't configurable, so everyone runs the same setup. No extra signature is needed: iroh already authenticates the sender, and the owner holds the key anyway.

### What this doesn't cover

- **An owner who means to read prompts.** Everything above runs as the owner's uid and is reported by the owner's own ibd. Root, a modified ibd, an edited start script or `LD_PRELOAD` can all get around it. The debugger check misses `/proc/<pid>/mem` reads by root, because those don't set `TracerPid`. Only confidential-computing hardware would fix this. Running ibd and the runtime as a dedicated system user was considered and left out: nothing short of deliberate tampering reads prompts today, and it would need root to install.
- **The API key is readable** in `/proc/<pid>/environ` by the owner's own programs. It stops web pages and other users, not the owner.
- **Cache timing between friends.** RustingStrata reuses the KV cache when a request extends the previous one. A friend could time their own requests to guess whether another friend's prompt started the same way. RustingStrata's `--api-keys` (per-key cache) would separate friends; the owner's launch script would have to pass it.
- **Unmanaged runtimes** (`manage = false`) get none of the model protections, so they fail `managed` and `sandboxed` and can't share.
- **A made-up report.** A relayed report is only as honest as the friend who passed it on. One friend could invent a report and keep prompts away from another for 30 days. The report shows who passed it on.
- **What the model writes to the files it may update.** A modified runtime could hide data in them. That's the same as the deliberate-owner case above.

### Still to do

- Show the report in the GUI.
- Hash the runtime binary itself. Today only the start program is hashed.

## People and machines (built 2026-12-14)

A person has one or more machines. The first machine creates a person key (`person.key`) and keeps it; it signs the roster, a versioned list of the person's machine ids and names. Every machine sends the roster in its presence; friends keep the highest valid version and accept any machine on it. Removing a machine is a new roster without it, which a stolen machine can't undo, because it doesn't have the person key. The cost: losing the first machine means starting over as a new person.

- friends.toml lists people (name, optional nickname, person id). `name` is the name the person chose (`profile.name`), sent in every presence and in invites, and updated when they change it; `nickname` is ours alone. Per-friend caps are keyed by person id, so they survive a rename. Older entries with a single machine `id` still work; they become the person when that machine sends a roster that includes itself.
- Usage, energy, allowances and live watts are kept per person.
- A debugger seen on any of a person's machines blocks all of them.
- Our own machines exchange the friend list (with removal markers, newest change wins) inside presence, never sent to friends. Only our own actions (invite, remove, nickname) move an entry's `updated` time; automatic changes (a friend's new name, group friends coming and going) don't, so they can't overwrite a nickname or a direct friendship set on another of our machines. They use each other with no allowances or privacy gate, ahead of friends' machines. Their energy is measured, but kept apart from sharing totals and budgets.

Invites (`ibd invite`, `ibd device link`, `ibd join`) are one-use codes valid for 24 hours. A code holds the person id, the inviting machine's id, a random 128-bit token and the expiry: 89 bytes, as 124 characters of base64url. Only the token's hash is stored. A join uses a separate iroh protocol, which a stranger can reach only while an invite is open; the main protocol still drops strangers before reading anything. An invite is used up before the reply is sent.

### Groups (built 2026-12-14)

A group is a set of people who are all friends with each other. Anyone in it can share its code and remove people; the code keeps working until a member makes a new one. Each member's own budgets and allowances still apply to everyone.

- A group is an Ed25519 key that every member holds (`groups.json`, mode 0600). Its id is the public key. The member list (`GroupDoc`: members with the version they joined at, removals with the version they happened at, the code's token hash) is signed by the group key. A person is in the group when they joined after their last removal.
- Members send each other the list, the code's token and the machine lists (rosters) of the other members, inside presence and only to members. Lists merge as a union and are re-signed one version up, so changes made on two machines at once both survive.
- The code is `ibg1-` + base64url(group id, the contact machine's id, the 16-byte token). Joining uses the invite protocol (`Kind::Group`); while a machine is in any group it accepts join attempts from strangers, and checks the token against the group's list.
- Friends who came only through groups (`direct = false`, `groups = [...]`) are added and dropped as lists change. Removing a friend you also share a group with is refused: remove them from the group instead.
- Removing someone makes a new code, since they know the old one. The member doing it tells everyone, the removed person included (they get the list without the code or rosters), before dropping group-only friends; the removed person's machines then drop the group and its friends.
- Limit: anyone with the group key can sign a list. The app drops the key's use once you're removed, but a removed member running modified software keeps the key and could sign a list that adds them back or adds someone else. Making a new group key on removal and giving it only to the remaining members would close this; not built yet.

### Group totals

Each machine reports, per group, what it served to the group's current members (tokens, energy, timings), sent only to members of that group and to our own machines. The group page sums these across members. So totals are all-time between current members, including traffic from before the group existed, and a pair of people in two groups counts in both. Good enough to show what a group does together; not an accounting.

### Specs

Presence carries the machine's specs (OS, CPU and threads, RAM, GPUs with VRAM), read from /etc/os-release, /proc and nvidia-smi or sysfs. Friends see them on the person and group pages.

### Setting up our other machines (admin protocol, built 2026-12-14)

A desktop can set up any of our machines, so a server never needs its files edited. The app calls `POST /ib/remote {device, method, path, body}` on its own ibd, which forwards the call over a separate iroh protocol (`inferencebuddy/admin/0`) to that machine.

- The receiver accepts only peers on our own roster (`friends.peer(id).own`): a friend's machine, a removed machine or a stranger is refused before the request is read.
- Only an allow-list is forwarded: settings (read and write), status, runtime profiles (list, save, delete, test) and restart. Invites, groups, rosters and the friend list can't be changed this way, so a stolen machine still on the roster could change our other machines' settings but can't add people; removing it from the roster cuts it off.
- The receiver replays the call on its own loopback API with its own token; the token never leaves the machine.
- Restart re-executes ibd in place (same pid), so it works without systemd.
- Update (`/ib/update`, `/ib/update/check`, `/ib/update/apply`) is on the list. It takes no arguments that matter: what gets installed is decided by the signed release manifest alone (see Updates), so a stolen machine on the roster can make our machines update, but only to a genuine release.

### Updates (built 2026-12-14)

Releases are built by CI (`.github/workflows/release.yml`) on Ubuntu 22.04 for x86_64 and aarch64 Linux, as plain binaries `<program>-<arch>-linux`, with `SHA256SUMS`, `install.sh` and `latest.json`.

- **Trust.** `latest.json` is `{manifest, sig}`: the manifest (version, notes, and per target each program's URL and sha256) is signed with an ed25519 release key. Its public half is compiled in (`ibd/release-key.pub`), and the private half is the `IBD_RELEASE_KEY` CI secret, kept offline otherwise. ibd only installs a manifest that verifies, a version newer than its own, and files whose sha256 matches. Every install re-fetches the manifest, and no caller (app, CLI, admin protocol) can pass a URL, file or version. Debug builds accept `IBD_UPDATE_URL`/`IBD_UPDATE_KEY` for tests; release builds ignore them.
- **Who may self-update.** Only a copy with `install.json` beside it (written by `install.sh`), in a folder it can write. Builds from source (`target/`, `~/.cargo`) and package-managed copies get the banner with the reason. That also keeps a test daemon from replacing a developer's binary.
- **Install.** Download each program the receipt lists into its folder (`.<name>.new`), check its sha256, run it with `--version` (this catches a wrong architecture or a glibc that's too old), then wait up to 10 minutes (6 hours for auto-update) for friends' requests to finish. Rename the app first and ibd last, keeping hard links as `*.previous`, then restart in place. The app notices that its own binary was replaced (`/proc/self/exe` is "(deleted)") and offers to restart.
- **Checking.** 2–12 minutes after start, then every 22–26 hours, if `[update] check` (default on) or `auto` (default off). The check is a plain GET to GitHub, which reveals the IP address and version (docs/privacy.md).
- **Versions.** One workspace version for both programs; the release tag must match it. Presence carries `version`, so Your machines shows each machine's version and offers Update on those behind.
- **The first time.** Machines from before this (0.1.0, or source builds) lack the routes and the receipt, so they're updated by running the installer once.

### Servers

`owner.mode`: `idle` (desktop), `always`, or `on_demand`. Servers skip idle detection (no Wayland needed). The controller keeps the model loaded while the machine is free and the model is wanted. It is wanted when friends are allowed in (budgets, hours) and the mode isn't on_demand, or when a request came in within `unload_after_s`. Requests from our own machines count even while friends are kept out. A request for an unloaded model wakes the controller and waits for the load (up to `ready_timeout_s` + 30 s). Presence says `loaded` and `on_demand` (will load for you), so requesters route there too, preferring loaded machines and their own. Model ids are remembered between runs (`models-<runtime>.json`). Editing the shared model's profile, or anything else that applies only at start, restarts ibd in place right away when nothing would be cut off (model not loaded, no request or test running); otherwise the app shows the restart banner. The local API serves this machine's own model too, through the same handler as requests from our other machines (an in-memory pipe instead of an iroh stream), so it's tried first and the usual limits and counting apply. "Share now" (`POST /ib/share-now`, kept in `share-now` in the home folder) counts as away for the controller, so the idle mode can be turned on by hand. For a script, the app asks ibd to read it (`POST /ib/runtime/inspect`, allowed between your own machines, so it reads the files on the machine that runs them; nothing is run): folders of the programs and files it names outside the allowed ones (never home itself or folders with secrets), the port from `--port`/`--addr`/`PORT=`, and the engine, which gives the API key variable (llama.cpp `LLAMA_API_KEY`, RustingStrata `STRATA_API_KEY` plus its VRAM reserve call, vLLM `VLLM_API_KEY`; otherwise a single `*_API_KEY` named in the script or the engine's binary). The `api_key` check is verified, not assumed: after start, an empty chat request without the key must be refused (401/403). A profile's `model` overrides discovery: the machine offers exactly that id (plus aliases), and a request for an alias is rewritten to it, so a script whose server lists no models, or the wrong one, still works.

## Routing

A machine advertises **model cards**, not bare names: the id its runtime expects, the aliases friends may ask for, the family, context length, and (when the runtime reports them) capabilities and parameter count. Cards travel in presence, so a requester can tell before dialling whether a machine has the model at all.

The requester picks a machine in this order:

1. Drop machines that are offline, paused, have used up today's allowance there, or fail a privacy check. Each one is remembered with the reason, so "nothing is available" can say why.
2. Match the request to a card: exact id, then alias, then the same family when `client.allow_substitution` is `family`, and finally any fitting card when the request itself was `auto`. The request's `model` is rewritten to that machine's canonical id.
3. Rank the rest with `client.prefer`:
   - `own`: your own machines first, then friends.
   - `loaded`: a machine whose model is already loaded, even over a cold own machine.
   - `balanced`: load, measured speed, reliability, energy price and the energy debt with each person.
   - `speed`: fastest measured decode, then load.
   - `cheap`: the owner's advertised price per kWh, then speed.
   - `even`: who has served you more than you served them (kWh), so the pool evens out.
   Ties rotate with a per-request jitter, so equal machines take turns. `client.rank` can favour one person (a weight) or block them entirely.
4. Try up to six candidates. If the first answers with a retryable error before any bytes reach the caller (`busy`, `model_mismatch`, `not_available`, `runtime_error`, a runtime 429/5xx, or a dropped connection), the next candidate is tried. Absolute errors (`400`, `path_not_allowed`) are returned as they are, because another machine won't fix them.
5. A conversation can stick to the machine that first answered it (`client.sticky_sessions`, keyed by `x-inferencebuddy-session` or OpenAI's `prompt_cache_key`), so its prompt cache stays warm. It moves on the next request if that machine is cooling or gone.

Virtual model names make policies explicit: `pool/auto` uses the configured preference, `pool/fast` prefers measured speed, `pool/cheap` prefers cheap energy, and `pool/best` prefers the largest model it can. They are listed at `GET /v1/models` next to the real ids.

The requester also has limits of its own (`client.max_concurrent`, `max_wait_s`, `daily_tokens`, `daily_kwh`): requests beyond the concurrency limit wait in this process, a cold machine only gets `max_wait_s` of patience, and the daily limits stop sending work once reached. Friends' use of your machine is not counted toward them.

Owner-side admission is a small fair queue (`capacity.rs`): a global running limit (the owner's setting, or the runtime's parallel slots), an optional per-friend limit (a shared default plus per-person overrides), a bounded queue with a timeout, and a `busy` reply with a retry hint when there is no room. The owner's own machines can jump friends' queued requests (`owner.own_preempts`). The owner also validates the requested model before the runtime sees it and returns `model_mismatch`, so a stale card costs one retry rather than a failed request. A friend's per-person model allow-list, daily kWh/token cap and reciprocity cap (`owe_limit_kwh`) are enforced there too.

## Presence

Each daemon pushes a short status to every friend whenever it changes (loaded, serving, owner back, offline) and every minute; the reply carries the friend's status back. Requests go only to friends whose last report (under 150 s old) says they're available, so an offline friend never delays anything. A daemon sends "offline" as it shuts down. A friend that can't be reached is retried 5 s later, then 10, 20, … up to 5 minutes, and the first push waits (up to 10 s) until this machine reaches an iroh relay. Before, a failed first dial meant a 60 s backoff that the next one-minute push could fall inside, so two machines starting together could take two minutes to see each other.

Load changes travel separately and much faster. When a request starts or ends, the owner sends a small **route card** to `/ib/route` (coalesced to at most one every 250 ms): availability, loaded/on-demand, model cards, running and queued counts, limits, price and the last load time. The full report (history, schedule, groups, privacy, usage) keeps its one-minute cadence. A requester ignores a route card older than 30 s and falls back to the last full report, so a lost lightweight update never makes a machine look offline.

## Token usage

Both sides count tokens for every request as the response streams past, keeping only the numbers. The owner records what each friend used on their machine; the requester records what it used on each friend's. Each person's totals (used and served) are part of their presence, so friends can see them. When the runtime doesn't report usage, counts are estimated and marked.

The owner also times streamed replies, the way `bench_rs.py` does: time to first token (from the request reaching ibd to the first streamed text, so prefill and any wait in the runtime count) and decode speed (output tokens after the first, over the time from first to last streamed text). Only sums are kept, per friend, and shared in presence, so friends see each machine's speed. Non-streamed replies aren't timed (prefill and decoding can't be told apart). Measured with RustingStrata through a friend (2026-12-14, 6 replies of 400 tokens): ibd's figures matched the client's own timing within 0.3 tok/s and 0.01 s.

Both sides also keep a **recent calls** log (`calls.json`, capped at 500, metadata only): when, the model that answered, the person and machine, the direction (sent, served locally), outcome, status, tokens, time to first token, decode speed, energy and duration. It powers the app's Usage → Recent calls table and is never sent anywhere by itself.

Live watts per friend: the GPU's draw above the baseline plus `extra_watts`, split evenly between running requests, the same split the kWh accounting uses.

## Availability and schedules

- Every daemon records its own availability (online, and actually serving) as time spans. Friends fetch it straight from the owner over iroh, which already proves who sent it; signing the records only becomes necessary once coordinators relay them.
- Owners post an **expected schedule**, e.g. "usually free weeknights 23:00–08:00".
- The app shows both together, expected versus actual, plus a reliability score: how often the machine was really available when it said it would be.

## Decided

- **GUI toolkit: Slint** (2026-12-13). The owner preferred how it looks over Kirigami.
- **Headless machines** (2026-12-14): no GUI on them. The app runs on desktops; servers are set up from the desktop app over the admin protocol (or with the CLI). No web UI (a second interface and a listening port to protect).
- **Distribution and updates** (2026-12-14): public GitHub releases with a one-line installer into the home folder (no root, no distro packages yet), Linux x86_64 and aarch64. Update alerts are on by default; auto-update is opt-in. Windows is a separate, later port.
- **App settings apply live** except the mode (it decides how idleness is watched) and the requester's routing preferences, which apply at restart; the app says so. Pausing is its own flag (`owner.paused`), separate from the debugger lockout, which only a restart clears.
- **Routing** (2026-12-14): model cards with exact → alias → family matching and opt-in substitution; a preference policy (`own`, `loaded`, `balanced`, `speed`, `cheap`, `even`) with virtual `pool/*` names; retry the next machine on any retryable pre-content error; sticky conversations; owner-side fair admission with a bounded queue, per-friend limits and `busy` retry hints; and requester-side concurrency and daily limits. Energy debt feeds the `even` policy; per-person ranks from the config file adjust any policy.

## Open questions

1. **Coordinator scope**: does the first version ship with a coordinator at all, or only direct friend-to-friend connections?
2. **Pool-wide admission**: the requester currently retries a busy machine elsewhere; should it instead remember per-person queue estimates and wait rather than bounce?
3. **Model price beyond energy**: owners advertise the electricity price, not a token price; should a richer price signal be part of the protocol?

## Suggested first milestone

Two machines, no coordinator:

1. `ibd` creates its key, detects KDE idle, and starts and stops the `run-rusting.sh` profile.
2. A friend is added by key, and an OpenAI-compatible request travels over iroh to the idle machine and streams back.
3. A per-session limit, plus the "owner came back" grace-period stop.
4. A CLI status command. The GUI comes after.
