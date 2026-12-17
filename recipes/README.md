# Recipes

A recipe is a ready-made setup for serving one model on one kind of machine: which engine to
download, which model files, and how to run them. `ibd recipes` lists them and says which ones
fit your computer.

## Add yours

1. Copy [`qwen4-35b-a3b-vulkan-16g.toml`](qwen4-35b-a3b-vulkan-16g.toml) and change it.
2. Put the minimum memory your setup needs under `[needs]`, and the machines you actually tested it on under `[[tested]]` (at least one).
3. Open a pull request. `cargo test -p ibd` checks the file.

## Rules

- **Data, not scripts.** A recipe lists downloads and arguments for the engine. It can't run commands of its own.
- **Downloads** come from `github.com` or `huggingface.co` over https. The engine needs a SHA-256 (`sha256sum` of the file you tested). Hugging Face reports each model file's hash, and the download is checked against it.
- **The runtime is always sandboxed**, kept out of swap, and listens on `127.0.0.1` only. `{port}` is required in the arguments.
- **Different CPUs:** the thread count defaults to physical cores minus 3. If you found a better number for a CPU, add it to `threads_by_cpu` (matched by part of the CPU's name, e.g. `"9900X"`).
- Say what you measured in `note`, and put anything a user must know in `notes`.

## One recipe for several systems

`os` can be a list: `os = ["linux", "windows"]`. The `[engine]` download is the Linux (or macOS) build; add an `[engine.windows]` table with the Windows build's `url` and `sha256`. The model files and arguments are shared, so they must work on both. The Windows engine is saved as `engine/<name>.exe`, and `nice` is ignored there.

## Placeholders in `run.args`

`{dir}` the recipe's folder · `{port}` the runtime's port · `{threads}` the thread count above · `{cores}` physical cores · `{cores-N}` cores minus N (at least 1).
