# lamasery

A home for your llamas: pick a model from a menu, run it with llama.cpp or
Basalt, watch its colored output, and point the web UI, Claude Code or any other tool
at it.

```
cargo build --release
./target/release/lamasery -c lamasery.yaml      # or put lamasery.yaml next to the binary
./target/release/lamasery -c lamasery.yaml qwen # skip the menu, start a matching model
./target/release/lamasery -c lamasery.yaml check  # validate, print each server command
./target/release/lamasery init                  # write an example config next to the binary
```

Without `--config`, lamasery reads `lamasery.yaml` next to its own binary.

## While a model runs

| key | |
|---|---|
| `o` | open the server's web UI in your browser |
| `t` | launch a tool (Claude Code, a shell with OpenAI env vars, ...) against the model |
| `r` | restart (or start again after it exits) |
| `l` | pause / resume log output |
| `c` | clear the screen |
| `q`, `ctrl-c` | stop the server and go back to the menu (`ctrl-c` twice kills) |

Tools start in the directory you ran lamasery from. To use another one, press
`d` in the `t` menu (or pick "Working directory") and type a path; tab completes
it. It stays set for every tool and model until you quit lamasery.

Tools run in this terminal above the status bar, which stays visible (model
status, VRAM and RAM, tok/s). The server keeps running and you're back in
the session when the tool exits. lamasery emulates the terminal for the tool,
so scrolling back through the tool's output with the terminal's own
scrollback doesn't work while it runs.

When a tool exits, or lamasery does, everything the tool started is stopped
too, including daemons it put in the background. Desktop apps that run in their
own systemd scope are left alone. To keep something else running, start it from
the tool with `setsid systemd-run --user --scope <command>`.

## Config

See [lamasery.example.yaml](lamasery.example.yaml) for every option. In short:

```yaml
llama_server: ${llama}/build/bin/llama-server
vars:
  llama: ~/Documents/Code/llama.cpp
common_args:          # given to every model
  -fa: on
models:
  - name: Qwen3.6 35B
    model: ${llama}/Qwen3.6-35B-A3B-MTP-UD-Q4_K_XL.gguf
    port: 8080
    alias: qwen3.6      # the model id tools ask for
    args:
      -c: 131072
      --no-warmup: true
      --chat-template-kwargs: '{"preserve_thinking": true}'
tools:
  - name: Claude Code
    command: claude
    env:
      ANTHROPIC_BASE_URL: ${base_url}
      ANTHROPIC_MODEL: ${model}
```

`args` can also be a list of shell-style strings (`- -c 131072`). Each entry is
split into words like a shell would, so quote anything that must stay one word.

A tool can also be downloaded and configured by lamasery. `download` pins a
release file by url and sha256; it's fetched into `tools/<tool>/dist` (next to
the config, gitignored) on first launch and again when either value changes.
`files` are config files written at every launch with the placeholders filled
in, so they always match the running model. The example config sets up the
[pi](https://github.com/earendil-works/pi) coding agent this way:

```yaml
  - name: pi
    download:
      url: https://github.com/earendil-works/pi/releases/download/v1.6.0/pi-linux-x64.tar.gz
      sha256: ef77dbe4379b3bdeb425a1e1b862fa3c915c255000dfe4965c98eee96a5765d1
    command: ${tool_dir}/dist/pi/pi
    args:
      --model: lamasery/${model}
    env:
      PI_CODING_AGENT_DIR: ${tool_dir}/agent
    files:
      agent/models.json: |
        {"providers": {"lamasery": {"baseUrl": "${api_base}", ...}}}
```

## Basalt models

[Basalt](https://github.com/FahadAlAlawi/basalt-RTX40) is another engine for
NVIDIA cards. It runs `.basalt` packs of the models it supports. Point
`basalt` at its binary (run `uv sync` in its folder first) and mark the models
that use it; llama.cpp stays the default:

```yaml
basalt: ~/basalt/bin/basalt
basalt_args:          # given to every basalt model
  --kv: int8
models:
  - name: Qwen4 35B (basalt)
    backend: basalt
    model: ${models}/Qwen4-35B-A3B-NVFP4.basalt
    alias: qwen4
    max_output: 32768   # what tools ask for at most; basalt has no -n
    args:
      --max-context: 131072
```

`common_args` only go to llama-server.

Basalt can't run MCP servers, so when `mcp_servers` is set lamasery puts a
small proxy on the model's port. A second llama-server, without a model and
using no VRAM, serves llama.cpp's web UI and runs the MCP tools; everything
else goes to basalt, which listens on a free local port. Basalt's own page is
still there: its address is shown once the model is ready. This needs a
working `llama_server` and a loopback `host`; otherwise basalt runs on its
own, without the tools, and the log says why.

## MCP servers

`mcp_servers` gives every model the same MCP tools: lamasery passes them to
llama-server (`--mcp-servers-config`), which runs them and offers their tools
in its web UI. Basalt models get the same UI and tools (see above). Keys go in `lamasery.env` next to the config (or the
`env_file` you set), one `NAME=value` per line, and are written as `${NAME}`:

```yaml
mcp_servers:
  github:                      # a program llama-server starts (stdio)
    command: github-mcp-server
    args: [stdio]
    env:
      GITHUB_PERSONAL_ACCESS_TOKEN: ${GITHUB_TOKEN}
  mail:                        # an HTTP server
    url: https://mail.example.com/mcp
    headers:
      Authorization: Bearer ${MAIL_TOKEN}
```

```sh
# lamasery.env (chmod 600)
GITHUB_TOKEN=github_pat_...
MAIL_TOKEN=...
```

These tools show up in the web UI. Tools you launch with `t`
talk to the model's API and don't see them; to give one the same servers,
write `${mcp_servers}` (MCP client JSON, keys filled in) into one of its
`files`. The example config does this for pi with
`agent/mcp.json: ${mcp_servers}`.

llama-server only starts stdio servers, so for a `url` it runs
`lamasery mcp-bridge`, which forwards to the server over HTTP and trusts the
system's certificate store (a local CA works).

Keys are only filled into `mcp_servers`, never into llama-server's command
line, so `check` and the logs don't show them. The filled-in config is
written to `$XDG_RUNTIME_DIR/lamasery/` (mode 600) before each start.
