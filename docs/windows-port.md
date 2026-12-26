# Windows port: implementation plan

Status: **implemented; running and sharing a model was checked on a real Windows 10 with a
fake model server (see [testing](testing.md)), not yet with a GPU.** Phase 5 is the Inno Setup installer in
`contrib/windows/`, Windows job in `release.yml`, Windows targets in `make-manifest.sh`,
`inferencebuddy.exe --autostart on|off` for the installer; CI installs, upgrades and uninstalls with it. The plan below is kept as written; where the code
differs, the notes in each phase say so. Hosting on a GPU is not claimed to work until a real
Windows box passes the acceptance test in section 4: Wine cannot exercise AppContainer,
the job object, WER, the firewall, or the GPU.

Owner chose **full hosting** (not use-only). Written against `main` at `945f0a9`
(0.2.2 + release commit). Supersedes the earlier plan at `windows-port-plan` (`95e747d`),
which predates `update.rs`, `router.rs`, `capacity.rs`, `calls.rs`, `model.rs` and
`inspect.rs`.

Target: Windows 10/11, x86_64 first (ARM64 later if wanted), per-user, no admin for normal
use. Linux behaviour must not change. Do not run `cargo fmt --all` in this repo (it breaks
the `| |` macro in `ibapp/src/main.rs`).

## 1. What v1 ships

A full Windows port: the app and daemon install and run per-user, use friends' models,
manage friends/devices/settings, show usage, update themselves, **and host a model when the
machine honestly passes all six privacy checks**.

Hosting is not forced on. The existing fail-closed rule stays: a machine that fails any
check does not share. On Windows the checks are backed by:

- **`managed`** — ibd starts the model itself; output discarded; job limits stop core dumps.
- **`api_key`** — fresh random key per run, verified by asking the server without it.
- **`sandboxed`** — AppContainer token (no outbound network, no filesystem access except
  explicit ACEs) plus a job object and a restricted/low-integrity token; the model may only
  write its private folder and the GPU shader caches, and may only listen on its own port.
  Requires a one-time loopback exemption for the AppContainer (section 4, Phase 3).
- **`no_swap`** — pagefile off **and** hibernation off. This is stricter than Linux's
  cgroup check and may require the owner to change machine settings; the app says which.
  (Default decision; see section 8.)
- **`ptrace_restricted`** — the model process gets a DACL that denies `VM_READ`,
  `VM_WRITE`, `DUP_HANDLE` and `CREATE_THREAD` to the owner; ibd verifies the DACL back.
- **`no_debugger`** — `ProcessDebugPort` plus a system-handle scan for another process
  holding a memory-read handle to the model, logged for 30 days.

Two honest Windows limits, documented in the app and `docs/privacy.md`:

- The model's private temp folder is **on disk**, owner-only, encrypted if the volume is,
  and deleted at unload. It is not tmpfs/RAM. The prompt buffers themselves stay in
  process memory, and `no_swap` covers swapping; this is still a weaker guarantee than
  Linux's tmpfs.
- Administrators/SYSTEM with `SeDebugPrivilege` can still read the model, exactly as root
  can on Linux. The docs already state that limit for root.

If AppContainer cannot start the owner's GPU runtime (CUDA is the likely problem;
Vulkan/D3D should work), the model won't start and the machine won't share. It fails
closed; it does not fall back to a weaker check under the same name. A named weaker
Windows check is a separate product decision and is not in v1.

## 2. What is already verified here

- `x86_64-pc-windows-gnu` target is installed. `x86_64-w64-mingw32-gcc`, `lld-link`,
  `clang` and `wine` are available; no `zig`, no `cargo-xwin`.
- `cargo check -p ibd --target x86_64-pc-windows-gnu` fails first at the unconditional
  `wayland-sys` (`std::os::unix::io::RawFd`); `landlock` and `nix` are also unconditional.
  No other blocker is known for `ibd`.
- Crates download normally; `windows 0.62.2` and `getrandom 0.4.4` are already in the
  lockfile through existing dependencies.
- `ibapp` is not cross-checked yet. Risks: Slint/winit/femtovg for windows-gnu, `arboard`'s
  `wayland-data-control` feature, and link-time Windows libs.

## 3. Work plan

### Phase 0 — branch, CI, baseline (hours)

- Branch `windows-port` from `main`; keep Linux unchanged.
- `.github/workflows/ci.yml`: add a `windows-latest` job with `cargo test --locked -p ibd`
  and `cargo build --locked --workspace`. Keep Ubuntu as the regression gate.
- Add a local `cargo check --workspace --target x86_64-pc-windows-gnu` cross-check.
  Native `windows-latest` (MSVC) is the source of truth.
- Record the Linux baseline (tests and workspace build) before changing anything.

### Phase 1 — platform layer, compile cleanly (1–2 days)

Split dependencies in `ibd/Cargo.toml`:

```toml
[target.'cfg(target_os = "linux")'.dependencies]
landlock = "0.4.8"
nix = { version = "0.32.0", features = ["signal", "process", "user", "resource", "poll"] }
wayland-client = "0.31.15"
wayland-protocols = { version = "0.32.13", features = ["staging", "client"] }

[target.'cfg(windows)'.dependencies]
windows = { version = "0.62", features = [
  "Win32_Foundation", "Win32_Storage_FileSystem",
  "Win32_System_Threading", "Win32_System_ProcessStatus",
  "Win32_System_Diagnostics_ToolHelp", "Win32_System_SystemInformation",
  "Win32_System_Power", "Win32_System_Registry", "Win32_System_JobObjects",
  "Win32_System_Console", "Win32_System_LibraryLoader",
  "Win32_System_RemoteDesktop", "Win32_System_Performance",
  "Win32_Security", "Win32_Security_Authorization", "Win32_Security_Isolation",
  "Win32_Graphics_Dxgi", "Win32_Graphics_Dxgi_Common",
  "Win32_UI_WindowsAndMessaging",
] }
getrandom = "0.4"
```

`ibapp/Cargo.toml`: move `arboard`'s `wayland-data-control` feature into a Linux target
block; use the default Windows backend elsewhere.

Keep the existing module names and cfg-gate internals, so call sites stay put:
`sandbox.rs`, `privacy.rs`, `runtime.rs`, `idle.rs`, `specs.rs`, `energy.rs`,
`update.rs`, `config.rs`, `identity.rs`, `invite.rs`, `strata.rs`, `inspect.rs`,
`ibapp/src/service.rs`, `ibapp/src/api.rs`, `ibapp/src/main.rs`.

| Surface | Current site | Windows implementation |
|---|---|---|
| Landlock trampoline, `wrap`, `exec_main` | `sandbox.rs` | no trampoline; AppContainer/job spawn directly |
| `private_dir` | `sandbox.rs` | `%LOCALAPPDATA%\inferencebuddy\run\<tag>`, owner-only DACL, low-IL label, wiped at unload |
| `random_hex` | `sandbox.rs` | `getrandom::fill` on both OSes |
| `swap_off_for`, `swap_scope_works`, `disk_swap` | `sandbox.rs`, `privacy.rs` | pagefile/hibernation checks; `swap_off_for` = pagefile off + hibernation off |
| `ptrace_scope`, `traced_in_group` | `privacy.rs` | DACL check + debugger/handle scan |
| process lookup/kill | `runtime.rs`, `ibapp/service.rs` | Toolhelp32; job object terminate |
| `/proc` paths | `runtime.rs`, `ibapp/main.rs`, `service.rs` | `current_exe`, `OpenProcess` + `QueryFullProcessImageName` |
| sysfs GPU/VRAM/power | `runtime.rs`, `idle.rs`, `energy.rs`, `specs.rs` | DXGI, PDH, NVML/ADLX |
| Wayland idle + `nix::poll` | `idle.rs` | `GetLastInputInfo`, `SHQueryUserNotificationState` |
| SIGPIPE/SIGTERM/prctl/rlimit/exec | `main.rs`, `sandbox.rs`, `runtime.rs` | cfg-gate; `tokio::signal::windows`; no `exec` |
| unix file modes | `identity.rs`, `invite.rs`, `update.rs` | `fs_private`: owner-only DACL (`D:P(A;;FA;;;OW)`) |
| `data_dir` / `$HOME` / `~` | `config.rs`, `ibapp/api.rs` | `data_local_dir()` (not Roaming), `home_dir()`, accept `~\` |
| Strata symlink | `strata.rs` | `std::os::windows::fs::symlink_dir`, copy/junction fallback |
| app subsystem | `ibapp/main.rs` | `#![cfg_attr(windows, windows_subsystem = "windows")]` in release |

**Done when:** `cargo check --workspace --target x86_64-pc-windows-gnu` is clean; Linux
tests and build are unchanged; `ibd.exe --help` and `ibd.exe id` work under Wine.

### Phase 2 — daemon usable on Windows (1–2 days)

Status: done. `ibd.exe run` starts, creates identity, binds the local API (with the same
token auth), and serves `/ib/status`. `platform_win.rs` implements specs, idle, GPU busy
and power, VRAM, pagefile/hibernation, WER dump detection, debugger/handle scanning, and
the process DACL read-back; each returns "unknown/fail" when the OS doesn't answer.

- Default home `%LOCALAPPDATA%\inferencebuddy` (never Roaming AppData, so `secret.key`
  can't roam to another machine).
- Signals: `ctrl_c`, `ctrl_break`, `ctrl_close`, `ctrl_shutdown`; no SIGPIPE/SIGTERM.
- Restart without `exec`: spawn a replacement with the same args, exit; the replacement
  retries the listen socket for a few seconds. Per-home named mutex
  (`Local\inferencebuddy-<hash>`) stops duplicates. App supervisor restarts on the
  reserved exit code.
- Runtime start/stop: `CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP`; `CTRL_BREAK_EVENT`,
  then `TerminateJobObject` after the timeout. (Hosting path goes through the sandbox in
  Phase 3.)
- Posture: all six checks computed honestly; `sandboxed` is `"none"` until Phase 3, so the
  machine only uses friends' models.
- CLI: all subcommands work (`id`, `friends`, `usage`, `status`, `invite`, `join`,
  `device`, `friend`, `update`, `idle probe`).

**Done when:** on Windows `ibd.exe run` creates identity, binds the local API, connects to
iroh, and a Linux friend sees it online; Windows can stream a reply from a Linux friend's
model.

### Phase 3 — Windows sandbox and hosting (the large part)

Status: implemented, not yet validated on real hardware. `ibd/src/sandbox_win.rs` is the
whole backend; `sandbox::wrap` starts `ibd __sandbox-exec SPEC -- model...`, and the helper
applies the sandbox, verifies it, writes the status file, and waits for the model. The
one-time loopback exemption is `ibd sandbox-setup` (elevated); without it the model's port
is unreachable and the run fails closed. Where the plan below differs:

- the private folder gets an owner-only DACL, not a low-integrity label (the AppContainer
  token is already the restricted side);
- WER is handled by `SetErrorMode` (inherited before creation) plus the job's
  `DIE_ON_UNHANDLED_EXCEPTION`; `managed` also fails if the owner configured WER
  `LocalDumps`, since that could write a crash dump of the model;
- `no_debugger` reads `ProcessDebugPort` and scans the system handle table for
  `PROCESS_VM_READ` holders, while the process DACL is what prevents new attachments.

Implement in `sandbox.rs` / `privacy.rs` (Windows branches), with small helpers:

1. **Private folder.** Create `...\run\<tag>` with an owner-only DACL (no inheritance) and
   a low-integrity label; set `TMP`/`TEMP` to it for the child; delete at unload.
2. **Job object.** `CreateJobObjectW`; `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`,
   `JOB_OBJECT_LIMIT_DIE_ON_UNHANDLED_EXCEPTION`, `JOB_OBJECT_UILIMIT_*`; assign the child
   before it runs (`CREATE_SUSPENDED`, `AssignProcessToJobObject`, `ResumeThread`).
3. **AppContainer profile.** `CreateAppContainerProfile` (fixed name
   `InferenceBuddy.Model`; derive the SID if it exists) with no capabilities. Build the
   child token with `PROC_THREAD_ATTRIBUTE_SECURITY_CAPABILITIES` via
   `InitializeProcThreadAttributeList` / `UpdateProcThreadAttribute`.
4. **Filesystem ACEs.** Grant the AppContainer SID read/execute on the runtime binary,
   model files, profile `read` paths, system folders (usually already grant
   `ALL APPLICATION PACKAGES`), and read/write on the private folder and GPU shader cache
   dirs. Deny everything else by omission (AppContainer default).
5. **Network.** AppContainer has no outbound network. Add a loopback exemption for the
   package (`NetworkIsolationSetAppContainerConfig` or `CheckNetIsolation LoopbackExempt`),
   which needs elevation once. The installer/app offers a clearly labelled one-time step;
   without it the model's listener is unreachable and hosting stays off. The exemption
   alone also lets the model connect to anything listening on this machine, which Linux's
   Landlock forbids. The same elevated setup therefore installs persistent Windows
   Filtering Platform filters (IPv4 and IPv6, `ALE_AUTH_CONNECT`, matched on the
   AppContainer's package SID) that block every connection the model starts; accepting
   ibd's connection is another layer: a permit filter (from this machine only, in its own
   high-priority sublayer with the action right cleared) allows it, because Windows otherwise
   drops connections to a container's listener even with the loopback exemption, and the
   container needs the `privateNetworkClientServer` capability to listen at all. The helper refuses to start the model
   unless both filters exist. Not enforced: the model may *bind* other loopback ports (only
   local programs could reach them).
6. **Process DACL.** After creation, set a DACL on the model process that grants the owner
   only `PROCESS_QUERY_LIMITED_INFORMATION | SYNCHRONIZE | PROCESS_TERMINATE` and denies
   `VM_READ`, `VM_WRITE`, `DUP_HANDLE`, `CREATE_THREAD`. Verify by reading it back and fail
   `ptrace_restricted` if it doesn't match. The DACL also carries an `OWNER RIGHTS`
   entry limiting the owner to `READ_CONTROL`: without it the owner of a process object can
   always rewrite its DACL and grant itself memory access. The checks look at the **model's**
   pid, which the helper records (`.sandbox.pid`); the child `ibd` spawns is the helper.
   ibd's own process gets the same DACL at startup (Linux's non-dumpable equivalent).
7. **Core dumps/WER.** `SetErrorMode(SEM_NOGPFAULTERRORBOX)`; job limit
   `DIE_ON_UNHANDLED_EXCEPTION`; `WerAddExcludedApplication` for ibd; verify with a
   deliberately crashing child and `LocalDumps` set.
8. **Debugger detection.** `NtQueryInformationProcess(ProcessDebugPort)` for the child,
   plus `NtQuerySystemInformation(SystemExtendedHandleInformation)` for other processes
   holding a `PROCESS_VM_READ` handle; log hits in `privacy.json` (existing 30-day log).
9. **Memory posture.** Read pagefile presence (`NtQuerySystemInformation` or
   `GetPerformanceInfo`), hibernation (`powercfg /a` / registry), pagefile encryption
   (`fsutil behavior query EncryptPagingFile` / registry), and BitLocker (`manage-bde` or
   WMI). `no_swap` passes only with pagefile off **and** hibernation off.
10. **Hardware/idle** (can land in parallel or just after): PDH GPU util, DXGI free VRAM,
    NVML/ADLX watts, `GetLastInputInfo` / `SHQueryUserNotificationState`, WTS session
    lock/switch, `PowerSetRequest` while serving.

**Done when:** with a model profile and a real GPU runtime, a Windows machine reports all
six checks, hosts, and a Linux friend gets a streamed answer; with any check removed (or
AppContainer unset) it refuses to share and says why. Wine cannot validate AppContainer,
GPU, firewall, or WER; this phase's acceptance test is a real Windows box.

### Phase 4 — app, service, and Windows UX (2–3 days)

- `Supervisor` split in `ibapp/src/service.rs`: `Systemd` (current code unchanged) and
  `Windows` (spawn detached with `CREATE_NO_WINDOW`, log to `ibd.log`, pid file,
  `OpenProcess` + `QueryFullProcessImageName`, stop via authenticated loopback control,
  `TerminateProcess` last).
- Autostart: `HKCU\...\Run` starts `inferencebuddy.exe --start-ibd`, which has no console, so
  no window appears. (A Task Scheduler task was planned and shipped until 0.2.7, but Windows
  refused its XML every time, and it would have opened a console window.) No Windows Service (session 0 has
  no idle input, no notifications, restricted GPU).
- `ibd_binary()` looks for `ibd.exe` beside the app, on PATH, then `~/.cargo/bin`.
- Windows setup copy: replace `mkdir -p ~/.config/systemd/user` / `loginctl enable-linger`
  wizard steps; "as a background service (systemd)" → "in the background"; Share page
  shows the six-check posture and what to change, not a dead switch.
- Specs: registry CPU name, `GetActiveProcessorCount`, `GlobalMemoryStatusEx`, DXGI
  adapters + VRAM, `nvidia-smi.exe` fallback; OS name from build number (≥ 22000 = 11).
- Clipboard: arboard Windows backend; keep Linux feature target-gated.

**Done when:** `inferencebuddy.exe` opens on Windows, starts ibd, shows friends/usage,
joins with a code, streams a chat from a friend's model, leaves ibd running when closed,
and can start at login.

### Phase 5 — installer, updates, release (1–2 days)

- Per-user installer (Inno Setup recommended; zip + `install.ps1` for the first internal
  build) into `%LOCALAPPDATA%\Programs\InferenceBuddy`; Start Menu entry; optional
  autostart; uninstaller keeps `%LOCALAPPDATA%\inferencebuddy`.
- Updates: `target()` = `x86_64-windows`; `scripts/make-manifest.sh` accepts `-windows`
  names; release workflow adds `windows-latest`. Replace by renaming the running `.exe` to
  `.previous`, renaming the new file into place, deleting `.previous` next start; no
  `chmod`. Stage and run `--version` before swapping.
- Firewall: first run prompts for `ibd.exe` (iroh UDP). Explain it; if declined, relays
  work but direct connections don't.
- Authenticode signing is separate from the manifest signature; decide the route before
  advertising downloads.
- Docs: install, privacy (per-OS table and the two honest limits), README platform line,
  this plan updated with what shipped.

**Done when:** a clean Windows VM installs without admin, runs, updates both programs, and
uninstalls cleanly.

## 4. Test matrix

| What | Where | Gate |
|---|---|---|
| Linux regression | Ubuntu CI | `cargo test --locked -p ibd`, `cargo build --locked --workspace` |
| Windows compile | `windows-latest` CI + local gnu cross-check | `cargo test -p ibd`, `cargo build --workspace` |
| Daemon smoke | Wine / Windows CI | `ibd id`, `--help`, `run` against a mock model, loopback API |
| Two-home e2e | Linux host, one ibd under Wine | invite/join, presence, request through the mock model |
| Sandbox unit tests | Windows CI | DACL/SDDL construction, pagefile parsing, debugger scan on self, job limits |
| Hosting acceptance | **real Windows + real GPU** | all six checks, model loads under AppContainer, Linux friend streams |
| App smoke | real Windows VM | launch, start/stop, settings, join, chat, autostart |
| Installer/update | clean Windows VM, non-admin | install/run/uninstall, signed update, rename-swap |

## 5. Risks / unknowns

- **Slint cross-build for windows-gnu** may fail on libs or accesskit; native MSVC CI is
  the fallback. If painful, keep the local check to `-p ibd`.
- **Wine is not Windows.** It cannot validate AppContainer, loopback exemption, GPU,
  firewall, WER, Task Scheduler, or the Slint window. Real Windows validation is required.
- **AppContainer + CUDA** is the main hosting risk; Vulkan/D3D should work. If CUDA fails,
  Windows CUDA hosts cannot share; that is a real limit, not a bug to paper over.
- **Loopback exemption needs elevation once.** This is the one admin step; document it and
  make the app explain it. If the owner refuses, hosting stays off.
- **Restart without `exec`** needs a deliberate test: port bind race, duplicate instances,
  pid file, reserved exit code.
- **Update rename semantics** differ from Linux; the current hard-link swap will not work.
- **A model can't open its own process.** The access rules that keep other programs out of the
  model's memory also apply to the model itself, so anything that opens its own process by id
  (for example `WSADuplicateSocket`, Rust's `TcpStream::try_clone`) fails. RustingStrata's
  own code doesn't do that; llama.cpp, CUDA and the graphics drivers haven't been checked. An
  engine that does would load but drop its connections.
- **Code signing** is a distribution decision; unsigned builds get SmartScreen warnings.

## 6. Rough size

Full port with hosting, assuming a real Windows box available for the sandbox spikes:
compile/platform 1–2 days, daemon 1–2, sandbox/hosting 1–2 weeks, app/service 2–3 days,
installer/update 1–2 days, plus hardware validation. The hosting part is the long pole and
its CUDA/loopback outcome cannot be promised from Linux.

## 7. Decisions taken for this plan (defaults)

1. **Scope:** full hosting, with automatic use-only fallback when checks fail.
2. **`no_swap`:** pagefile off **and** hibernation off. Encrypted pagefile on BitLocker is
   not enough for this check (can be revisited).
3. **`sandboxed`:** AppContainer required; job/low-IL alone is defence in depth and does
   not pass.
4. **Private folder:** on disk, owner-only DACL, encrypted volume assumed, deleted at
   unload; documented as weaker than Linux tmpfs.
5. **Loopback:** one-time elevated exemption; app/installer explains it.
6. **Installer:** Inno Setup per-user (zip/PS1 for the first internal build).
7. **Signing:** open; decide before public download.
8. **Architecture:** x86_64 only for v1; ARM64 later.
9. **Locked screen:** counts as away/idle.

If any of 2–4 is unacceptable, say so before Phase 3; the code will still fail closed until
the policy is settled.

## 8. Non-goals for v1

- No Windows Service, no machine-wide install, no admin for normal use (only the one-time
  loopback exemption and pagefile/hibernation changes the owner chooses).
- No ARM64, winget, or MSI unless asked.
- No UI redesign; only platform copy and capability states.

## 9. Known gaps against Linux (state these in the app and `docs/privacy.md`)

- The private run folder is on disk, not RAM. Anything the runtime writes there reaches the
  disk until unload.
- `no_swap` is machine-wide (no pagefile, no hibernation file), and a complete-memory crash
  dump (`CrashDumpEnabled = 1`) or WER `LocalDumps` makes `managed` fail.
- An administrator (SeDebugPrivilege) can bypass the process DACL, as root can on Linux.
- The model can bind other loopback ports (see Phase 3, item 5).
- `ibd/tests/windows_sandbox.rs` (CI job `windows-sandbox`) is the acceptance test for the
  sandbox: it runs on a real Windows runner and checks listen, no outbound connect, no
  profile access, and no memory-read or WRITE_DAC on the model from another process.
- Verified on a real Windows runner (CI job `windows-sandbox`, 2026-12-15): the container
  starts, can listen, cannot connect out (even to loopback), cannot read the user's profile,
  and the model cannot be opened with `PROCESS_VM_READ` or `WRITE_DAC` by another program of
  the same user (an elevated administrator holding SeDebugPrivilege still can). Still
  unverified: a GPU and the pagefile/hibernation checks.
- A real machine showed that a non-administrator gets `0x5` (access denied) reading the
  filters, which stopped the model from starting. `sandbox-setup` now sets each filter's
  DACL (administrators/SYSTEM full, everyone else read), also on filters from an older
  setup, so it has to be run once more after updating.
- What the runner taught us, now in the code: the AppContainer profile must be *created*
  (deriving its SID does not create it, and a process cannot start in a container that does
  not exist); the container needs `privateNetworkClientServer` and a WFP permit filter in a
  high-priority sublayer before ibd can connect to its listener (the loopback exemption alone
  lets the container connect out, not ibd connect in); folder DACLs must be edited through a
  handle (SetNamedSecurityInfo re-propagates through whole trees and took minutes).

- **Swap on Windows (no_swap).** ibd never changes the owner's swap settings (turning the
  pagefile off or encrypting it is too invasive, and encryption may be unsupported). The check
  follows macOS: what lands on disk must be unreadable. Pagefile off or encrypted
  (`NtfsEncryptPagingFile`, in place before this boot) or the system drive under
  BitLocker/Device Encryption (`BitLockerStatus\BootStatus`); and hibernation off or the
  drive encrypted. Unverified on a real machine: the BitLocker registry value.
