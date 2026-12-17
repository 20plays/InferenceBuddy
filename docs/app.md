# The app

The app is how you use InferenceBuddy on a desktop: everything ibd can do is in it. [Screenshots](screenshots.md).

## First start

The app asks what friends should call you and what this computer should be called (it suggests the computer's own name). Then you choose how to share it: **Model shop** (a ready-made setup that downloads and starts by itself), **set it up yourself** (a model file or your own script), or **only use friends' machines for now**. When you join your other machine instead, the name you typed is used for this computer.

## Pages

- **Home**: whether your machine is sharing (pause and resume), friends' power draw, speed, energy today against your budget, who's using it now, and your pool of machines.
- **Chat**: ask a model in your pool. Replies stream in, and each one's footer says which machine served it, the speed, and the time to first token. `pool/auto`, `pool/fast`, `pool/best` and `pool/cheap` ask the pool to choose (see [other programs](openai-api.md)). Nothing is saved. Attach a picture with the image button, or **Paste picture** for one on the clipboard, if the model can see images.
- **Coding agent**: Chat has no tools and can't touch files, so for real work use [OpenCode](https://opencode.ai) (open source, MIT): **Chat → Coding agent**. If OpenCode is already installed, nothing is installed. If it isn't, the popup says so, and only when you press Install does the app run OpenCode's own installer in a terminal window (it puts OpenCode in `~/.opencode/bin` and may add it to your shell profile). **Add the pool to OpenCode** adds an "InferenceBuddy pool" provider to your own OpenCode settings (`~/.config/opencode/opencode.jsonc` or `.json`), with the models your pool lists right now; press it again when the models change. The app doesn't start OpenCode or ask for a folder: start it wherever you like and pick a model with `/models`. The rest of the file, comments included, is left as it is, and a copy is kept the first time (`*.inferencebuddy-backup`). Your default model is only set if you have none. Models starting with `me/` only ever run on your own machines; any other model can be answered by a friend's machine, which then sees what the agent reads. The popup appears once, the first time you chat.
- **People**: invite a friend or paste a code you got; your groups and friends. Click a group or a person to open their page.
- **Group page**: what the group served in total (tokens, energy and cost, replies), how many machines are sharing now, and every member with each of their machines: status, models, speed, time to first token, tokens served, GPU and memory. **Invite people** shows the group's code; you can also remove someone or leave.
- **Person page** (a friend, or yourself): tokens and energy they served to friends and used on friends' machines, what they used on yours and you on theirs, how much of the last week they were available and how well they kept to their schedule, an hour-by-hour availability grid for the last 7 days with their expected free times outlined, and each machine's specs. For a friend you also set a nickname, a daily limit, or remove them.
- **Your machines**: every machine of yours with its specs and status. **Rename** (on your first machine) changes a machine's name, which friends see next to yours. **Set up** opens Model & schedule and Settings for that machine, **Add a machine** walks you through adding one, and you can remove one.
- **Usage**: energy over the last week, who used how much on whose machine, and **Recent calls**: the last 500 requests with the model that answered, who asked and who served it (a friend's machine, or this one), tokens, speed and how it went. The All / Mine / Friends' buttons show every request, only the ones you asked for, or only your friends' requests to this machine. Only metadata is kept, never prompts or replies.
- **Model & schedule**: set up the model this machine shares. Say how it starts:
  - **A model file**: pick a GGUF file, and llama.cpp's `llama-server` runs it.
  - **My own script**: just the command that starts your model server. When you press **Test it** or **Save**, InferenceBuddy reads the script (and the scripts it runs) and fills in what's empty: the address it answers on, the folders outside the script's own that the locked-down model needs (a program or model kept elsewhere), and how its engine takes an API key. Known engines get their set-up too: RustingStrata is told to leave 2 GiB of graphics memory for your desktop, and Strata shares its learned expert profiles and calibrated speed settings with copies you run yourself, new models included. The test then asks the server for its **Model ID**, the model name it expects in requests, and uses that (replacing a name the server doesn't know). It also checks the server really refuses requests without the API key, and says if friends' machines would still refuse it, and why.
  - **Already running**: a server you started yourself, with its address and model ID.

  Everything else (the name friends see, other model names, context length, port, environment, sandbox folders) is under **More options**. Test it before sharing.

  Then choose when to share: while you're away (after how many minutes), **when I'm not busy**, always, or when asked. **When I'm not busy** is for a computer you're sitting at but not pushing hard (a video, a call): the model loads once everything else has used little GPU and processor for a while (25% and 50% for a minute by default, not counting the model itself) and there is enough free memory for it (a recipe's RAM and video memory needs), and unloads within seconds when a game or render starts using more than twice that, or memory runs short; friends' running requests are cut then. On Linux the model's own use is measured exactly and left out; on Windows and macOS only the whole GPU is seen, so it is judged while no request is running. **More options** there has the rest: waiting for games and videos, how long to keep serving after you come back, the longest request, the GPU-busy check, and when you expect to be free.
- **Settings**: your name, electricity price and budgets, **Serving friends** (requests at once, queue length, each friend at once, and whether your own machines go first), **Choosing a machine** (preference, keep conversations together, allow a similar model, how many requests to forward at once, how long to wait for a cold model, and your own daily token/energy limits), sharing hours, and the background service (log, restart, stop, start at login).

  **Requests at once** follows the runtime's own parallel slots when left empty. **Preference** decides what the pool picks first: your own machines, already-loaded models, balanced (load, speed, reliability, price and energy debt), fastest, cheapest energy, or even with friends. **Allow a similar model** only helps when the exact model isn't free; it can use another name from the same family. Routing preferences apply at the next restart, which the app offers right away when nothing is running.

- **Share now** (on Home and in the status card, when sharing waits for you to step away): share right away, as if you'd left, until you turn it off. It stays on across restarts.

Settings are saved into `config.toml`, keeping its comments. Budgets, hours, pause and your name apply at once. Changes to the model, its settings, or the mode need ibd to restart: it does that by itself when the model isn't running, and otherwise the app offers it (a restart would cut off friends' requests).

At the bottom of the sidebar is the **address for other AI apps**: point any OpenAI-compatible program at it to use your pool. See [other programs](openai-api.md).

## The tray icon

The app puts its logo in the system tray (Linux with KDE, or GNOME with the AppIndicator extension; the Windows notification area; the macOS menu bar), with a colored banner under it: green when a model is loaded, amber when sharing is paused, red when something needs attention, grey when no model is loaded or ibd isn't running. Hover for details. Closing the window then only hides it. Click the icon to bring it back (on Windows; right-click for the menu), or use the menu: **Open InferenceBuddy**. **Quit (keeps sharing)** closes the app and leaves ibd running; **Stop sharing and quit** also stops ibd. Without a tray, closing the window closes the app, as before.

## Friends

On **People**, click **Make an invite code** and send the code in any chat. They paste it under **Got a code?** and you're friends, both ways. A code works once, within 24 hours, and only while your ibd is running.

Friends show by the name they chose for themselves (in their Settings), and it updates when they change it. If you'd rather call someone something else, set a **Nickname** on their page; only you see it, and your other machines pick it up. Daily limits belong to the person, so they still apply after a rename.

## Groups

On **People → Create group**, then open the group and click **Invite people** to see its code. Send it to anyone.

- Everyone who joins becomes friends with everyone else in it. Each person's own limits still apply.
- Anyone in the group can share the code or remove someone.
- Removing someone makes a new code, and the old one stops working.
- The code works until someone makes a new one.
- The group page's totals cover everything current members ran on each other's machines, including from before the group existed. Members share these totals only with each other.

## Updates

When a new release is out, a banner says so, with **Update now**. Friends' running requests finish first, then the service restarts into the new version for a moment. If the app itself was updated, the banner then offers **Restart the app**. **Settings → Updates** shows your version, checks now, and has two switches: look for new versions (on by default) and install updates by themselves (off by default). [How updates are checked →](install.md#updates)

## Several machines

Friends are people: someone with a gaming PC and a home server is one friend with two machines.

- To add a machine, click **Your machines → Add a machine** and follow the steps. Pick a desktop or a server, install InferenceBuddy on it, and enter the code: on a desktop, choose **This is another of my machines** when the app first opens; on a server, run `ibd join <code>`. The guide notices when the machine joins and offers to set it up. Do this before adding any friends on the new machine. The new machine takes your name.
- **Set up** on any of your machines opens Model & schedule and Settings for it, with a banner saying which machine you're changing, so a server without a screen is managed from your desktop. **Restart** there restarts that machine's ibd. Only your own machines can do this, and only for the model, schedule, settings and restart: invites, groups and machine lists can't be changed remotely.
- **Your machines** shows which InferenceBuddy version each machine runs. When a newer release is out, **Update to …** updates that machine from here, and the sidebar counts the machines that are behind. See [Updates](install.md#updates).
- Your friends learn about the new machine by themselves, and the new machine gets your friend list.
- Your machines use each other with no limits or budgets, before friends' machines, and that use isn't counted as sharing.
- Your first machine holds the key that signs your list of machines, so add and remove machines there. If you lose the first machine itself, you start over as a new person and invite your friends again.
