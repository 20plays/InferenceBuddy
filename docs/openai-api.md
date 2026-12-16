# Using your pool from other programs

Point any OpenAI-compatible client at `http://127.0.0.1:11500/v1`. The app shows this address at the bottom of its sidebar, with a copy button.

- `GET /v1/models` lists the models you can use right now: this machine's own model while it's loaded, then the ones your other machines and available friends serve. It also lists the pool names below.
- A request goes to a machine that can serve the model it names: this machine first (it doesn't leave the computer), then your other machines, then friends. **Settings → Choosing a machine** changes the order (own, loaded, balanced, speed, cheap, even).
- If the exact model isn't free and **Allow a similar model** is on, another name from the same family may answer. The request is rewritten to that machine's own model id.
- A conversation can stay on the machine that first answered it (`x-inferencebuddy-session`, or OpenAI's `prompt_cache_key`), so its prompt cache stays warm. Send a new `x-inferencebuddy-session` value to move it.
- If a machine is busy, loading, or doesn't have the model after all, ibd tries the next one before any bytes reach your program. Errors that only concern your request (a malformed body, a path that isn't shared) come back unchanged.

## Pool names

Ask for one of these instead of a real model id:

| Model | Meaning |
| --- | --- |
| `pool/auto` | Use the configured preference. |
| `pool/fast` | Prefer the fastest measured decode speed. |
| `pool/cheap` | Prefer the owner's cheapest electricity price. |
| `pool/best` | Prefer the largest model a machine can serve. |

`auto`, `any` and an empty model name mean the same as `pool/auto`.

## Choosing a person

Put a person's prefix in front of any model name to send the request to that person's machines only:

| Model | Goes to |
|---|---|
| `sam/qwen4-35b-a3b` | Sam's machines, any variant or recipe of that model |
| `sam/Qwen4-35B-A3B-Uncensored-GSQ-RCO-IQ3_XXS` | Sam's machines, that exact variant |
| `sam/pool/fast` | Sam's machines, whichever model is fastest |
| `me/qwen4-35b-a3b` | Your own machines |

The prefix is the name you see for that person in the app (your nickname for them if you set one), in lower case with dashes. Two people with the same name get `-2`, `-3`. `GET /v1/models` lists every prefix that exists right now, so a tool can show a picker.

A named person's request is never sent to anyone else: if they are offline, busy or don't serve it, you get an error that says so. Leave the prefix off to let the pool choose.

Recipes and fine-tunes of one model share a name up to its size (`qwen4-35b-a3b`), so `person/qwen4-35b-a3b` picks whichever one that person runs.

## Responses and errors

A forwarded reply carries `x-inferencebuddy-friend`, `x-inferencebuddy-device` and `x-inferencebuddy-model`, saying which machine and model answered. The app's Chat uses them in its footer.

Errors are JSON with `error.message` (a sentence you can show as it is, like "Dana's PC is offline" or "this computer is busy right now") and `error.code`: `computer_offline`, `computer_busy`, `computer_unavailable`, `computer_error` or `model_unavailable`. A harness can show the message, or retry on `computer_busy`.

`GET /v1/models` includes each model's context window when known, as `context_length`, `max_model_len`, `max_context_length` and `context_window`, so clients that look for any of those names find it. Images (`image_url` parts, including base64 data URLs) are forwarded unchanged.

If nothing could answer, ibd replies `503` with a short explanation of what it passed over and why (offline, paused, no such model, privacy check, busy). When a machine's daily allowance for you is used up, it replies `429`. A `429` from a busy machine includes a hint, and ibd moves on to the next one; if every candidate is exhausted, the last explanation is returned.

Each daemon tells its friends when its availability changes (and every minute), and sends a small, faster load update when requests start and end, so requests only go to friends who said they're available and not full.

Before a request leaves your machine, ibd strips fields that identify you. See [privacy](privacy.md).
