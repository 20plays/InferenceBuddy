# Product

<!-- impeccable:product-schema 1 -->

## Platform

Native Linux desktop app (KDE Plasma first), built with Slint. Headless servers run only the `ibd` daemon and have no app.

## Users

A mixed circle of friends:
- **Rig owners**: people with a gaming PC or always-on AI server who run a local model (e.g. RustingStrata, llama.cpp) and lend it out while they're away.
- **Casual friends**: people who just want to use the pool, may never have configured a model server, and should never need a terminal or a text file.

Both open the app to check that sharing is working, see who is using what, manage friends and groups, and chat with the pool.

## Product Purpose

InferenceBuddy lets a group of friends share idle AI compute privately. Your machine loads its model while you're away (or all the time, for a server), friends' requests travel to it peer-to-peer over iroh, and you keep control of electricity: budgets, per-friend allowances, kWh and cost reporting. Success: friends get fast answers from each other's GPUs, owners trust that prompts stay private and their power bill stays within their limits, and nobody edits a config file.

## Positioning

Friend-scale, not a marketplace: no accounts, no coordinator, keypair identities and invite codes. Prompt privacy is enforced and checked on every owner's machine (sandboxed model, no swap, debugger detection with snooping reports broadcast to friends), and everyone runs the same uniform setup. Energy, not money, is the shared currency.

## Operating Context

- The app is a window on the local `ibd` daemon (local HTTP `/ib/` routes guarded by loopback + control token). Starting the app makes sure ibd runs; closing it leaves ibd sharing.
- People join by pasting codes into chat apps: one-use friend invites, one-use machine-link codes, and reusable group codes.
- One person can own several machines (desktop, laptop, headless server); their own machines use each other freely.
- Sharing modes: while away (desktop idle), always (server), on demand (load on request, unload when quiet).
- Other programs use the pool through the local OpenAI-compatible endpoint; the app also has a simple built-in chat.

## Capabilities and Constraints

- Everything ibd can do must be reachable in the app: model setup, sharing mode and idle rules, energy budgets and hours, per-friend allowances, friends, groups, machines, usage, privacy status.
- Speed matters (a tuned local model runs ~60–90 tok/s); the app must not add latency.
- Privacy is non-negotiable: the app never shows other people's prompts, and the owner can see as little as possible of friends' traffic.
- Linux only for now; Slint licence (GPLv3 vs royalty-free) is undecided.

## Brand Commitments

Name: InferenceBuddy. The owner chose Slint for how it looks and wants the app to feel like an elegant, beautiful SaaS dashboard, not a utilitarian tool. Standing preference (2026-12-14): the category standard played straight, at the craft level of Linear and Tailscale admin; Inter and Lucide icons bundled.

## Evidence on Hand

No testimonials, users or benchmarks beyond the owner's own measurements. Do not invent any.

## Product Principles

1. No text files, no terminal: every setting has a home in the app, explained in plain words, with technical detail available to rig owners.
2. Trust is visible: privacy checks, snooping warnings and energy use are shown plainly, never buried.
3. The owner stays in control of their machine and electricity at all times.
4. Friends first: joining, inviting and using the pool should take one code and one click.
