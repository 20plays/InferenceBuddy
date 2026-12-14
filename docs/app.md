# The app

The app is how you use InferenceBuddy on a desktop: everything ibd can do is in it. [Screenshots](screenshots.md).

## Pages

- **Home**: whether your machine is sharing (pause and resume), friends' power draw, speed, energy today against your budget, who's using it now, and your pool of machines.
- **Chat**: ask a model in your pool. Replies stream in, with speed and time to first token. Nothing is saved.
- **People**: invite a friend or paste a code you got; groups (create one, share its code, remove people, leave); friends, with per-friend daily limits.
- **Your machines**: add a machine with a code, remove one.
- **Usage**: energy over the last week, and who used how much on whose machine.
- **Model & schedule**: set up the model this machine shares. There are three ways:
  - pick a GGUF file for llama.cpp's `llama-server`;
  - give your own start command;
  - point at a server that's already running.

  Test it before sharing. Then choose when to share (while you're away, always, or when asked) and when you expect to be free.
- **Settings**: your name, electricity price and budgets, sharing hours, and the background service (log, restart, stop, start at login).

Settings are saved into `config.toml`, keeping its comments. Budgets, hours, pause and your name apply at once. The model and mode apply when ibd restarts, which the app offers to do.

At the bottom of the sidebar is the **address for other AI apps**: point any OpenAI-compatible program at it to use your pool. See [other programs](openai-api.md).

## Friends

On **People**, type what you'll call someone and click **Make code**. Send them the code in any chat. They paste it under **Got a code?** and you're friends, both ways. A code works once, within 24 hours, and only while your ibd is running.

## Groups

On **People → Create group**, then send the group's code to anyone.

- Everyone who joins becomes friends with everyone else in it. Each person's own limits still apply.
- Anyone in the group can share the code or remove someone.
- Removing someone makes a new code, and the old one stops working.
- The code works until someone makes a new one.

## Several machines

Friends are people: someone with a gaming PC and a home server is one friend with two machines.

- To add a machine, click **Your machines → Make a machine code**, then paste the code on the new machine under **People → Got a code?** (or run `ibd join <code>` on a server). Do this before adding any friends on the new machine.
- Your friends learn about the new machine by themselves, and the new machine gets your friend list.
- Your machines use each other with no limits or budgets, before friends' machines, and that use isn't counted as sharing.
- Your first machine holds the key that signs your list of machines, so add and remove machines there. If you lose the first machine itself, you start over as a new person and invite your friends again.
