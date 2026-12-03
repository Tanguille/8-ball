# Development

The code is a Cargo workspace. `domain` holds questions, configuration, and verdict math. `store` is the SQLite storage, `backend` calls the model servers, `service` is the logic with its REST and MCP routes, `cli` is the `8ball` binary, and `bench` runs the [benchmark](benchmark.md).

Follow the [Rust style guide](rust-style.md) for source and tests. Write commits in Commitizen style, and write docs in the Plain mode of [SimpleEnglish](https://github.com/AminBlg/SimpleEnglish). Do not loosen a live test assertion to make it pass.

```sh
cargo fmt --all --check
cargo clippy --all-targets -- -D warnings
cargo nextest run
dev/models.sh up
cargo nextest run --test live --run-ignored only --no-capture
docker build -t 8ball:dev .
dev/image-smoke.sh 8ball:dev
claude plugin validate plugin --strict
```

When you change `plugin/`, bump `version` in `plugin/qwen-extension.json` and in each `plugin.json` under `plugin/`. To run the lint job locally, run `mise install`, then the commands in `.github/workflows/lint.yaml`.

The live tests need `dev/models.sh up`. On a CPU, run them with `-j 1` and `EIGHTBALL_TEST_TRIAGE_DEADLINE_SECS=240`, as CI does. `dev/models.sh` takes `up`, `bench`, `down`, `status` (the default), or `logs [service]`. It runs `d3`, `embed`, `rerank`, and `chat` from `dev/compose.yaml` on ports 9931 to 9934. `bench` also starts the [benchmark](benchmark.md) reference `big` on port 9935. `status` lists the containers, `big` too, with the health from their compose health checks. They use the same pinned llama.cpp image and models as the deployment, except for d3. Here d3 is vllm-d3-nano, because the deployed Decider Flash v1.3 is too slow on a CPU ([benchmark](benchmark.md#decider-flash-v13)). `dev/config.toml` is the matching configuration. `dev/image-smoke.sh <image>` tests the version, startup, SQLite initialization, authentication, and triage with a read-only root filesystem. The stack works with Docker and with rootless Podman, also with SELinux enforcing.
