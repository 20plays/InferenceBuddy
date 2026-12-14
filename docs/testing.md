# Status and testing

Early development. The daemon (`ibd/`) has been tested as several instances on one PC with a fake model server. Tested so far:
- requests stream over iroh, and strangers are refused;
- the session limit and the "owner came back" stop work;
- the model sandbox, swap-off and the debugger check work;
- snooping reports reach friends, survive the owner deleting their record, and reach a friend who was offline at the time through another friend;
- invites: pairing both ways, a used or expired code refused; linking a second machine, which friends learn about by themselves and which gets the friend list; removing a machine, which friends then refuse;
- own machines: served without allowances, kept out of the sharing totals, and still served when the energy budget has run out for friends;
- on_demand: loads at the first request (2 s with the fake server), unloads when quiet; always: loads at start;
- a debugger on one of someone's machines blocks all their machines, even after they remove that machine;
- groups, with four daemons (three people, one with two machines): joining by code, everyone becoming friends, the group reaching the second machine, removal reaching the removed person, and the old code refused afterwards;
- the app window, in a virtual display: it starts ibd itself and ibd keeps running when it closes; every page in dark and light against running daemons, chat streaming, the model editor and model test, pause/resume, invite and machine codes, Copy, saving settings (a bad number is refused), and removing a machine with a confirm step; friend removal reaches your other machines and the friend is refused;
- RustingStrata with the real model inside the sandbox: loads, answers through a friend at the same speed as without ibd, saves its expert profile, and unloads cleanly.

Not yet tested: real KDE idle detection and two separate PCs. See [DESIGN.md](../DESIGN.md).
