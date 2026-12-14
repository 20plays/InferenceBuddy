---
version: 1
slug: "ibapp-ui-app-slint"
primary_target: "ibapp/ui/app.slint"
related_targets: []
---

# InferenceBuddy app window

Scope: the whole Slint desktop app (ibapp/ui/app.slint). Mode: Operate.
Audience: rig owners and casual friends (see PRODUCT.md). Job: see that sharing works, who uses what and what it costs; manage friends, groups, machines, model and limits; chat with the pool. Constraint: everything ibd can do is reachable here; no text files, no terminal.
Chosen: the category standard (canon), executed at the craft level of Linear and Tailscale admin.

## Direction contract

THESIS: A calm, precise control room for a friends' AI pool: Linear's density and type discipline with Tailscale's machine-first lists. Refuses the generic KPI-card wall: one status line, one metrics strip, then the people and machines doing the work.
OWN-WORLD: Follows system light/dark. Dark: graphite ground #0E0F12, sidebar #0A0B0D, raised #15161A, hairline borders #24262C, text #ECEDEF/#A0A3AB, one clear blue accent #4F7BFF for primary actions and selection only; green/amber/red only for state. Inter throughout, 13px base, tabular numerals for every measurement; Lucide icons at 16px, 1.75 stroke. Hairline-divided rows, not card grids; 6px control radius, 10px panels; soft offset shadows only on popovers.
STORY: Open the app: know in one line whether your machine is sharing and why not; see power, speed and today's kWh; see who is using it. Then invite or join with one code, manage groups and machines, set up the model with a test, set limits, chat.
FIRST VIEWPORT: Left sidebar (you, nav with icons, live sharing pill with pause, endpoint address). Main: status title + reason + Pause/Resume primary; a single metrics strip (power now, speed, first token, today kWh with budget bar); "Using your machine now" rows; "Your pool" machine rows with dots, models, speed.
FORM: canon, chosen by the user over the roll; seed: 6f02fdda11950240 (position: standing exit).
Signature move: live power: the metrics strip's power figure and each user row carry a thin live bar that moves with watts drawn right now.
FINISH: unreviewed and undocumented is unfinished; this build ends with the finish review, the verdict, DESIGN.md, and every shipping raster carrying its provenance
