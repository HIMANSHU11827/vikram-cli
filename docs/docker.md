# Docker

> Verified against `101895d` on 2026-11-27. **Status:** Design only — the committed `Dockerfile`
> **does not build**, and that is not a documentation nicety: the build context it creates cannot
> resolve the workspace manifests. `docs/kubernetes.md` and `k8s/README.md` both tell you to run
> `docker build -t vikram:latest .`, so read this page first.

## Why the committed Dockerfile fails

`Dockerfile` copies exactly three things into the builder stage:

```dockerfile
COPY Cargo.toml Cargo.lock ./
COPY crates ./crates
RUN cargo build --release --locked -p vikram-cli
```

`crates/vikram-voice/Cargo.toml` depends on the vendored ASR crate by path:

```toml
wavo = { path = "../../vendor/wavo", default-features = false, features = ["hub"] }
```

`vendor/` is committed in this repo but is never copied into the image, so Cargo cannot load the
workspace manifest. Reproduced without Docker by recreating the build context (only `Cargo.toml`,
`Cargo.lock`, `crates/`) and running cargo against it:

```
error: failed to load manifest for workspace member `.../crates/vikram-cli`
Caused by: failed to load manifest for dependency `vikram-voice`
Caused by: failed to load manifest for dependency `wavo`
Caused by: failed to read `.../vendor/wavo/Cargo.toml`
```

**The fix is one line in the Dockerfile** (which this doc does not own):

```dockerfile
COPY Cargo.toml Cargo.lock ./
COPY vendor ./vendor          # <-- add this
COPY crates ./crates
```

`.dockerignore` already lets `vendor/` through (it excludes `target/`, `.git/`, `docs/`, `*.md`,
`.env`, `*.log` and the vendored source trees `codex/`, `gitui/`, `openhands2/`, `inspect_ai/`,
`harbor/`). Note that `*.md` only matches the repo root, so `crates/vikram-skills/builtin/*/SKILL.md`
— which is `include_str!`-ed into the binary — still reaches the build.

Until that line lands, build the binary on the host and copy it in, or use `install.sh --bin`.

## Build

```sh
# after adding `COPY vendor ./vendor` to the Dockerfile
docker build -t vikram:latest .
```

## Run (interactive TUI)

```sh
docker run -it --rm \
  -e OPENAI_API_KEY=$OPENAI_API_KEY \
  -v vikram-data:/data/vikram \
  -v "$PWD":/workspace \
  vikram:latest
```

The image entrypoint is `["/usr/bin/tini", "--", "vikram"]` with an empty `CMD`, so no arguments
launches the TUI. That needs a real TTY (`-it`); without one the TUI refuses to start.

## Run headless

```sh
docker run --rm \
  -e OPENAI_API_KEY=$OPENAI_API_KEY \
  -v vikram-data:/data/vikram \
  vikram:latest chat "explain this repo"
```

The arguments after the image name replace the empty `CMD` and are appended to the entrypoint, so
`chat "..."` is correct — do **not** repeat `vikram` there. (The comment at the bottom of the
`Dockerfile` says `docker run ... vikram chat "..."`; that would run `tini -- vikram vikram chat`.)

## docker-compose

```sh
OPENAI_API_KEY=sk-... docker compose up
```

`docker-compose.yml` keeps `stdin_open: true` + `tty: true` for the TUI, mounts the repo at
`/workspace`, and names the volume `vikram-data`. For a one-shot instead:

```sh
docker compose run --rm vikram chat "explain this repo"
```

## State and health

- State lives in the `vikram-data` volume: `VIKRAM_HOME=/data/vikram`.
- The `HEALTHCHECK` runs `vikram --version`. That proves the binary loads, not that a provider is
  reachable — a wrong API key still reports healthy.
- The daemon opens no port. Ingress exists only through `vikram gateway` with
  `GATEWAY_WEBHOOK_BIND` set *and* a webhook platform configured; an HTTP probe would lie, which is
  why there is none.
- The image runs as uid 1000 (`vikram`) with `VIKRAM_HOME=/data/vikram`; the Kubernetes manifests
  assume exactly that (`securityContext.runAsUser: 1000`, `fsGroup: 1000`).
- No `bubblewrap` in the image, so `security.sandbox` degrades to pass-through. The container
  boundary is the sandbox in a container deployment — see `docs/kubernetes.md`.

## Verified / not verified

| Claim | How it was checked |
|---|---|
| the committed `Dockerfile` fails on a missing `vendor/` | reproduced outside Docker with the same three-file context; cargo exits before compiling |
| `.dockerignore` does not exclude `vendor/` or the builtin `SKILL.md` files | `.dockerignore` read; `*.md` matches root only |
| the image layout (uid 1000, `/data/vikram`, tini, `vikram --version` health check) | `Dockerfile` read |
| an actual `docker build` succeeds after the one-line fix | **not run** — no Docker daemon on the verification host |
