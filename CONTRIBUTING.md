# Contributing to RIV

## Report a problem

Include the revision, operating system, `rustc -V`, exact command, expected behavior and actual result. For video or GPU issues, add the GPU model, driver, codec and PyAV version. For delivery problems, include the `tick`, `base` and `mode` around the failure.

Prefer a [synthetic scene](bench/README.md#cpu-smoke-test) or a minimal test case. Do not attach real desktop recordings, entire run directories or logs containing private paths. Report vulnerabilities [privately](SECURITY.md).

## Run the checks

Use stable Rust from the workspace root. The crates live in `core/`, `hybrid/`, `gpu/` and `web/`. To check just one, replace `--workspace` with `-p riv-core`, `-p riv-hybrid`, `-p riv-gpu` or `-p riv-web`.

```sh
cargo fmt --all -- --check
cargo clippy --locked --workspace --all-targets -- -D warnings
cargo test --locked --workspace
cargo doc --locked --workspace --no-deps
cargo run --locked -p riv-hybrid --example roundtrip
```

The default tests do not need a GPU or network access. For changes to these paths, also run the relevant checks:

| Area | Additional checks |
| --- | --- |
| Fragments and feedback | `cargo test --locked -p riv-hybrid --test packet_loop -- --ignored` uses two local UDP ports. |
| Browser binding | Install `wasm32-unknown-unknown` and run `cargo build --locked --release --target wasm32-unknown-unknown -p riv-web`. |
| Python tools | Use Python 3.12 and `ruff==0.17.8`. Run `ruff format --check bench hybrid gpu`, `ruff check bench hybrid gpu` and the [lossless smoke test](bench/README.md#cpu-smoke-test). |
| Video or hardware | Run the [PyAV switching test](hybrid/README.md#optional-video-backend) or [D3D11/NVENC checks](gpu/README.md#hardware-checks). Note any untested hardware paths in the pull request. |

See the [CI workflow](.github/workflows/ci.yml) for the complete sequence.

## Submit a change

- Use `type(scope): subject` for **both** the PR title and every commit subject, for example `fix(hybrid): reject a stale reference` or `feat(gpu,web): support 1920×1080 video`. A scope is required. Use short lowercase scopes and a concise imperative subject. Use `feat`, `fix`, `perf`, `refactor`, `test`, `docs`, `ci`, `build`, `chore`, `style` or `revert`.
- English is preferred for pull requests and commits, but CI accepts Unicode subjects in any language, including symbols and emoji. Use one space after the colon and no trailing whitespace.
- Keep each pull request focused. Describe the behavior change, checks run and any limitations. Include a regression test for a bug fix.
- Maintain one wire format during development. Change both endpoints, the [Core bitstream](docs/core.md) or [Hybrid wire format](docs/README.md), byte-level test vectors and [framing checks](bench/framing.py) together. Do not add legacy parsing paths or speculative fields. Keep hardware capability checks and test that rejected input cannot replace the displayed frame.
- For performance changes, compare identical inputs, dimensions, frame counts, settings and worker counts. Verify the reconstructed pixels first. Report bytes and time separately, and distinguish process wall time from codec compute time. Follow the [benchmark guide](bench/README.md).
- Write primary documentation in English. Keep `Cargo.lock` in the repository. Put local experiments under `runs/`; do not commit recordings, temporary files or build artifacts.
