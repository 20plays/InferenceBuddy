# macOS port

Status: **builds and runs for the owner; does not share with friends yet.** Nothing here has
run on a real Mac: the only checks so far are a type-check from Linux (`aarch64-apple-darwin`,
with stub headers standing in for the SDK) and the `macos` job in `ci.yml` (macos-latest, Apple
silicon). Intel Macs are not a target.

## What works (in code, pending a real Mac)

| Part | How |
|---|---|
| Specs | `sysctl` (`machdep.cpu.brand_string`, `hw.memsize`, `hw.logicalcpu`, `hw.physicalcpu`). An Apple GPU is listed with a share of unified memory as its "VRAM": 2/3 of RAM up to 36 GB, 3/4 above (Metal's default working-set limit). |
| Idle detection | `HIDIdleTime` from `ioreg -c IOHIDSystem`, polled twice a second. Strict mode (also wait for a busy screen) behaves like input mode. |
| Start at login | A LaunchAgent, `~/Library/LaunchAgents/app.inferencebuddy.ibd.plist`. Without it the app starts a detached `ibd run`, as on Linux without systemd. |
| Process control | Process groups and `killpg`, same as Linux. Core dumps off, `PT_DENY_ATTACH` on ibd. |
| Updates | The target is `<arch>-macos`. A release that has no macOS build says so and does nothing. |

## What does not exist yet

**A complete posture.** The model sandbox exists (Seatbelt, `ibd/src/sandbox_mac.rs`): deny by
default; read system folders and the profile's folders; write only the private folder; listen on the
model's one loopback port; no outbound network. CI runs it on a real Apple silicon runner
(`ibd/tests/macos_sandbox.rs`): a sandboxed process listens and answers, and cannot connect out or
read or write the home folder. What CI cannot check is a real model on the GPU: Metal and its IOKit
and Mach services are allowed broadly for now, to be narrowed once denials can be watched on a Mac
(`log stream --predicate 'eventMessage CONTAINS "deny("'`).

Two of the six privacy checks still fail (`no_swap`, `ptrace_restricted`), so a Mac does not share.
That is the existing fail-closed rule, not a macOS special case.

Open decisions for the owner:

- `no_swap`: macOS always swaps, to an encrypted volume, and a program cannot turn that off.
  Either the check is relaxed for an encrypted swap on macOS, or a Mac never hosts.
- `ptrace_restricted`: whether another program of the same user can read the model's memory
  (`task_for_pid`) needs measuring on a Mac before the check may pass.
- The private folder is in `$TMPDIR` (mode 0700), which is on disk. macOS has no tmpfs.

## Still to do

- Narrow the sandbox's Mach and IOKit rules, and the two posture checks above.
- Packaging: a `.app` bundle, ad-hoc signing at least; notarization needs an Apple developer
  account. The installer script and `release.yml` have no macOS branch.
- Recipes: the shop's one recipe is Linux and Vulkan. A Mac needs an engine with a Metal build
  and a recipe sized by unified memory (`fits()` currently adds the GPU and RAM check separately).
- Power readings: `powermetrics` needs root, so energy figures count nothing on a Mac.
- The CPU-power unlock card in the app is Linux only.
