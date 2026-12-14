# Using your pool from other programs

Point any OpenAI-compatible client at `http://127.0.0.1:11500/v1`. The app shows this address at the bottom of its sidebar, with a copy button.

- `GET /v1/models` lists the models your available friends serve.
- A request goes to a friend serving the model it names. Your own machines are tried first.

Each daemon tells its friends when its availability changes (and every minute), so requests only go to friends who said they're available.

Before a request leaves your machine, ibd strips fields that identify you. See [privacy](privacy.md).
