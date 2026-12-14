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
2. **Desktop app**: a native GUI built with **Slint** (pure Rust, no Qt build step). It talks to the daemon over a local socket (D-Bus or a Unix socket).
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

What the daemon does:

- **End-to-end encrypted transport.** iroh QUIC goes straight to the owner's daemon. Relays only ever see ciphertext.
- **Never stores prompts.** No prompt or response text is written to disk, logs or history. History keeps only metadata: when, who, token counts, energy.
- **Locks down the runtime.** The runtime runs in a sandbox (bubblewrap or systemd-run with private /tmp, no outbound network except its own loopback port, read-only home apart from its model folder). The daemon process sets `PR_SET_DUMPABLE=0` and rejects core dumps.
- **Checks the environment before serving, and reports the results:**
  - Who else can reach the runtime's port (it should listen only on loopback, or better, a Unix socket inside the sandbox).
  - The ptrace policy (`kernel.yama.ptrace_scope`), and whether any other process is attached to the runtime.
  - Whether core dumps are enabled. (A 9 GB `gpucore.*` file in `~/AI/qwen4-gsq-rco/` shows this machine does write them.)
  - Whether the runtime logs prompt text. The current RustingStrata log records only token counts, which is fine.
  - A hash of the runtime binary and the profile, so friends can see when they change.
- **Privacy posture report.** The results above go into a signed summary that requesters can see before they send anything, for example "sandboxed, no logs, ptrace restricted, core dumps off". Requesters can set a minimum posture they'll accept.

## Presence

Each daemon pushes a short status to every friend whenever it changes (loaded, serving, owner back, offline) and every minute; the reply carries the friend's status back. Requests go only to friends whose last report (under 150 s old) says they're available, so an offline friend never delays anything. A daemon sends "offline" as it shuts down.

## Token usage

Both sides count tokens for every request as the response streams past, keeping only the numbers. The owner records what each friend used on their machine; the requester records what it used on each friend's. Each person's totals (used and served) are part of their presence, so friends can see them. When the runtime doesn't report usage, counts are estimated and marked.

## Availability and schedules

- Every daemon records its own availability (online, and actually serving) as time spans. Friends fetch it straight from the owner over iroh, which already proves who sent it; signing the records only becomes necessary once coordinators relay them.
- Owners post an **expected schedule**, e.g. "usually free weeknights 23:00–08:00".
- The app shows both together, expected versus actual, plus a reliability score: how often the machine was really available when it said it would be.

## Decided

- **GUI toolkit: Slint** (2026-12-13). The owner preferred how it looks over Kirigami.

## Open questions

1. **Request routing**: when several friends are available, how is one chosen? Lowest latency, most free budget, or the friend you owe the least energy?
2. **Model matching**: requests name a model, but friends run different files. Match exact models only, or allow "any 30B-class model"?
3. **Requester-side limits**: should requesters also have budgets, so nobody drains the pool?
4. **Coordinator scope**: does the first version ship with a coordinator at all, or only direct friend-to-friend connections?

## Suggested first milestone

Two machines, no coordinator:

1. `ibd` creates its key, detects KDE idle, and starts and stops the `run-rusting.sh` profile.
2. A friend is added by key, and an OpenAI-compatible request travels over iroh to the idle machine and streams back.
3. A per-session limit, plus the "owner came back" grace-period stop.
4. A CLI status command. The GUI comes after.
