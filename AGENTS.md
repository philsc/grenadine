# Agent instructions

## Use Bazel for everything

Build, test, run, and lint everything in this repo with Bazel. Bazel provides the pinned Rust toolchain, the third-party crates, the Python interpreter, Node, and the formatters, so its results are the only ones that count.

Never invoke these tools directly, even if they are installed on the host:

- `cargo`, in any form (`build`, `test`, `run`, `check`, `clippy`, `fmt`, ...)
- `rustc`, `rustup`, `rustfmt`, `clippy-driver`, `wasm-bindgen`
- `pip`, `uv`
- `node`, `npm`, `npx`, `pnpm`
- `prettier`, `ruff`, `buildifier`, `taplo`

The `Cargo.toml` files exist only so that crate_universe and rust-analyzer see the same dependencies as Bazel. They are not a second build system.

Use plain `bazel` commands. `.bazelrc` already configures what this repo needs. Additional flags are not necessary.

## Keep private repositories private

Information from private repositories must never appear in this repository or on its GitHub pages. That covers code, tests, test data, code comments, commit messages, PR titles and descriptions, review comments, and issues.

This includes names of private repositories, their owners, branches, files, users, PR titles, and any of their content. Don't reference private repositories' PRs or issues either, not even by number or URL.

When a bug was found through a private repository, describe it in generic terms and reproduce it with made-up data.

## Commands

| Task                     | Command                                                                                             |
| ------------------------ | --------------------------------------------------------------------------------------------------- |
| Build everything         | `bazel build //...`                                                                                 |
| Run all tests            | `bazel test //...`                                                                                  |
| Run one test             | `bazel test //grenadine/core:core_test`                                                             |
| Run the UI tests         | `bazel test //grenadine/testing:ui_test`                                                            |
| Run the server           | `bazel run //grenadine/server -- --repo=PATH[:REMOTE]`                                              |
| Validate default inboxes | `bazel run //grenadine/server:validate_inboxes -- --repo=OWNER/NAME [--repo=...]`                   |
| Rebuild the test repo    | `bazel run //grenadine/testing:create_test_repo -- --other-user=NAME --clone-dir=PATH [--recreate]` |
| Lint                     | `bazel build --config=lint //...`                                                                   |
| Check formatting         | `bazel run //:format.check`                                                                         |
| Format files             | `bazel run //:format [-- PATH...]`                                                                  |

`--config=lint` runs clippy on the Rust targets and ruff on the Python targets.

`//:format` and `//:format.check` cover Rust, Python, Starlark, TOML, and, through prettier, HTML, CSS, Markdown, JSON, and GraphQL. `//:format.check` only reports problems.

Before pushing commits for a PR, run `bazel run //:format`. If it changes any files, fold those changes into the commits before you push.

## Dependencies

Rust crates: edit the relevant `Cargo.toml`, then run:

```sh
bazel run @rules_rust//tools/upstream_wrapper:cargo -- update --workspace --manifest-path=$PWD/Cargo.toml
CARGO_BAZEL_REPIN=1 bazel mod tidy
```

This is the only permitted use of cargo, and only through the Bazel wrapper above.

Reformatting a `Cargo.toml` changes the manifest digest in `cargo-bazel-lock.json`, so rerun `CARGO_BAZEL_REPIN=1 bazel mod tidy` afterwards.

Python packages: edit `requirements.in`, then run `bazel run //:requirements`. `bazel test //:requirements_test` checks that the lock is up to date. It's tagged `manual` because it needs the network, so `bazel test //...` skips it; run it by hand after changing `requirements.in`.

npm packages: edit `package.json`, then run:

```sh
bazel run -- @pnpm//:pnpm --dir $PWD install --lockfile-only
```
