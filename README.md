# InferenceBuddy

Share idle PC compute with friends so you can all run AI models.

## How it works

- **Idle agent**: you install a small agent that watches whether your computer has been idle for a set amount of time (you pick how long).
- **Load on idle**: once the machine is idle, an AI model is loaded onto it and it becomes available for inference.
- **Friends and pools**: friends add each other, or join a shared pool, so they can use each other's computers whenever those computers are available. This spreads the AI compute across everyone's machines.
- **Availability view**: friends can see which computers are available right now and how often each one has been available in the past (uptime history).
- **Expected schedules**: owners can post the times they *think* their computer will be on. These schedules show up in the same view as the machine's real availability history, so people can compare the two.

## Maybe later

- **Credits**: a credit system, such as earning credits for compute you share and spending them on compute you use.
- **Public network**: grow past friend groups into a large public pool. This is not planned yet.

## Status

Early development. The daemon (`ibd/`) has been tested as two instances on one PC with a fake model server: requests stream over iroh, strangers are refused, and the session limit and "owner came back" stop work. Not yet tested: real KDE idle detection, a real model, and two separate PCs. See DESIGN.md.

## Trying the daemon (milestone 1)

```bash
cargo build
./target/debug/ibd id                       # your id: send it to a friend
./target/debug/ibd friend add sam <sams-id>
./target/debug/ibd run                      # edit ~/.local/share/inferencebuddy/config.toml first
./target/debug/ibd status
```

Point any OpenAI client at `http://127.0.0.1:11500/v1`. Requests go to the first friend whose machine is idle and serving.
`scripts/mock-openai.py` is a fake model server for testing without loading a real model.
