# Privacy

ibd keeps prompts as private as software on someone else's computer can.

**On the machine running the model:**
- **ibd never writes prompts or replies anywhere.** It logs only who sent a request and how many tokens it used, it discards the model's own output, its memory is never swapped to disk (except on Windows, see below), and other programs can't read it.
- **The model is locked down** (Landlock) when ibd starts it:
  - It can't create files on disk. It may write to a private folder in RAM that's deleted at unload, to the GPU driver's shader caches, and to existing files the owner lists (friends see that list). So no logs, saved chats, prompt caches or crash dumps reach the disk.
  - It can't open network connections, send UDP (DNS included), or talk to other programs, apart from listening on its own port.
  - Its memory is never swapped to disk. Windows is the exception: a program there can't keep itself out of the page file, so parts of a prompt may end up on that machine's disk unless its drive is encrypted.
  - With `api_key_env` set, its API needs a fresh random key every time it starts, so web pages and other users can't use it.
- **ibd checks every 2 seconds that no debugger (gdb, strace) is attached to the model.** If one is, it cuts all requests, unloads the model and stops sharing until it's restarted. It also tells every friend right away:
  - Each friend gets a desktop notification and keeps its own copy of the report for 30 days, so deleting the owner's record or restarting ibd doesn't clear it.
  - Each friend passes the report on, so friends who were offline at the time hear about it too ("reported by …").
  - For those 30 days, no friend sends prompts to that machine, and the machine itself doesn't load the model to share.

**On the machine sending the prompt:** before a request leaves, ibd strips fields that identify you (`user`, `metadata`, `safety_identifier`, `prompt_cache_key`, `store`).

**Everyone gets the same setup.** There are six checks: `managed`, `sandboxed`, `no_swap`, `ptrace_restricted`, `api_key` and `no_debugger`. Every machine must pass all of them, except that `no_swap` is only reported on Windows, where hardly any PC would pass it. That can't be changed:
- Prompts only go to friends whose machines pass every required check.
- A machine that doesn't pass them all won't share. Its status says what's missing, e.g. `not sharing: lacks api_key`.
- `ibd friends` shows each friend's report, e.g. `managed, sandboxed, no swap, ptrace restricted, api key, no debugger`, and the files their model may update. A Windows machine that could write prompts to its page file says `may use the page file`.

**Update checks:** about once a day, ibd fetches `latest.json` from GitHub, which sees your IP address and InferenceBuddy version, as with any download. Nothing about you, your friends or your prompts is sent. Turn it off in **Settings → Updates**, or with `check = false` under `[update]`. Updates must be signed with the release key built into ibd (see [Updates](install.md#updates)).

**The limit:** the report comes from the owner's own copy of ibd. These protections stop accidents, other software and casual looking. They can't stop an owner who deliberately sets out to read prompts, for example as root or with a modified ibd, because the model has to see the prompt in plain text to answer it. Only share prompts with friends you'd trust with them. [DESIGN.md](../DESIGN.md#prompt-privacy) lists what each check does and doesn't cover.

## An example sandboxed runtime

The app sets this up for you. In config.toml, for a sandboxed runtime, list the folders it needs to read (the start script's own folder is included) and any existing files it needs to update. This profile has been tested with RustingStrata 1.8.2 inside the sandbox:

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

For Strata (RustingStrata and relatives) you don't need to list anything: ibd gives the sandboxed model a private copy of Strata's cache folder (`~/.cache/*strata*`: which experts stay in VRAM, and the speed settings `calibrate` found), and when the model stops, copies back only the profile and calibration files that changed or are new. A copy you start by hand and the one ibd starts share what they've learned, a model that has never run needs no first run outside ibd, and nothing in your home folder is writable by the model. Friends see `profile-*.f32` and `strata-*.json` listed under what the model may update. Before a file replaces yours, ibd checks it's complete (a model killed mid-save leaves a cut-off file) and keeps the previous version as `.prev`. If you changed the same file yourself while it ran, your version is kept. `write` below is only needed for other engines. It lets RustingStrata save its expert profile when it unloads: it learns which parts of the model get used most and keeps those in VRAM next time. Without it, the model runs from a profile that never improves. The file holds usage counts per expert, not text, and RustingStrata rewrites it in place. Only existing files can be listed, and the model may only rewrite them, not create anything next to them. A listed folder fails the `sandboxed` check. The file is named after the model's architecture. (For Strata none of this is needed: see above.)

The GPU driver's shader caches (`~/.cache/mesa_shader_cache`, `radv_builtin_shaders`, `nvidia`, `~/.nv`) are always writable in the sandbox. They hold compiled GPU programs only, and recompiling them at every load slowed answers down. Measured on an RX 9070 XT over 7 requests of 400 tokens, the sandboxed model decoded as fast as the unsandboxed one: 91–97 tok/s vs 81–97 tok/s, and through ibd and a friend 39.9 s in total vs 36.9 s run directly.

In the sandbox, RustingStrata can't update its own usage stats file (`~/.local/share/rusting_strata/usage.json`) or check for updates; both are harmless. If your start command is an interpreter such as `python3`, give its full path: anything found through a PATH folder in your home isn't readable in the sandbox.
