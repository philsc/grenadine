# Agent instructions

## Use Bazel for everything

Build, test, run, and lint everything in this repo with Bazel. Bazel provides the pinned Rust toolchain, the third-party crates, the Python interpreter, Node, and the formatters, so its results are the only ones that count.

Never invoke these tools directly, even if they are installed on the host:

- `cargo`, in any form (`build`, `test`, `run`, `check`, `clippy`, `fmt`, ...)
- `rustc`, `rustup`, `rustfmt`, `clippy-driver`, `wasm-bindgen`
- `pip`, `uv`
- `node`, `npm`, `npx`, `pnpm`
- `prettier`, `ruff`, `buildifier`, `taplo`

The `Cargo.toml` files exist only so that rules_rs and rust-analyzer see the same dependencies as Bazel. They are not a second build system.

Use plain `bazel` commands. `.bazelrc` already configures what this repo needs. Additional flags are not necessary.

## Keep private repositories private

Information from private repositories must never appear in this repository or on its GitHub pages. That covers code, tests, test data, code comments, commit messages, PR titles and descriptions, review comments, and issues.

This includes names of private repositories, their owners, branches, files, users, PR titles, and any of their content. Don't reference private repositories' PRs or issues either, not even by number or URL.

When a bug was found through a private repository, describe it in generic terms and reproduce it with made-up data.

## Commands

| Task                     | Command                                                                                             |
| ------------------------ | --------------------------------------------------------------------------------------------------- |
| Build everything         | `bazel build //...`                                                                                 |
| Run the non-UI tests     | `bazel test -- //... -//grenadine/testing:ui_test`                                                  |
| Run one test             | `bazel test //grenadine/core:core_test`                                                             |
| Run some UI tests        | `bazel test //grenadine/testing:ui_test --test_filter='test_a or test_b'`                           |
| Run the server           | `bazel run //grenadine/server -- --repo=PATH[:REMOTE]`                                              |
| Validate default inboxes | `bazel run //grenadine/server:validate_inboxes -- --repo=OWNER/NAME [--repo=...]`                   |
| Rebuild the test repo    | `bazel run //grenadine/testing:create_test_repo -- --other-user=NAME --clone-dir=PATH [--recreate]` |
| Lint                     | `bazel build --config=lint //...`                                                                   |
| Check formatting         | `bazel run //:format.check`                                                                         |
| Format files             | `bazel run //:format [-- PATH...]`                                                                  |

`--config=lint` runs clippy on the Rust targets and ruff on the Python targets.

`//:format` and `//:format.check` cover Rust, Python, Starlark, TOML, and, through prettier, HTML, CSS, Markdown, JSON, and GraphQL. `//:format.check` only reports problems.

Before pushing commits for a PR, run `bazel run //:format`. If it changes any files, fold those changes into the commits before you push.

## Testing a change

CI runs the full suite on every PR, so locally run only the tests that a change needs.

- Don't run `bazel test //...` or the whole `ui_test` locally, and don't put either in a plan's verification steps. The UI test depends on nearly everything, so almost any change makes all of it run again, and that's slow.
- Always run the non-UI tests. The command is the same for every change, and Bazel's cache skips the targets that a change doesn't reach.
- Run UI tests only when the change affects what the UI shows or does. Then run only the tests you added or edited, plus the few that cover the changed feature. A server-only change that `server_test` covers needs no UI tests.
- `--test_filter` is passed to pytest as `-k`. Join test names with `or` and pass the bare test name, not `Class.test_name`. `-k` matches substrings, so a name also selects every test whose name contains it (e.g. `test_a_merge` also runs `test_a_merge_failing_at_run_time_shows_the_error`); expect a few more tests than you named. A `|` regex makes every shard fail, and a class-qualified name selects nothing but still reports PASSED.
- To run one `server_test` test, run `bazel test //grenadine/server:server_test --test_sharding_strategy=disabled --test_arg=NAME`. With sharding on, `--test_arg` adds to each shard's tests instead of narrowing them, and Rust tests ignore `--test_filter`.
- In PR descriptions and replies, say which tests ran locally and that CI runs the rest.

## Dependencies

Rust crates: edit the relevant `Cargo.toml`, then run:

```sh
bazel run @rules_rust//tools/upstream_wrapper:cargo -- update --workspace --manifest-path=$PWD/Cargo.toml
bazel mod tidy
```

This is the only permitted use of cargo, and only through the Bazel wrapper above.

Don't skip the first command: Bazel doesn't report a `Cargo.lock` that's out of date with a `Cargo.toml`. If a new dependency seems to be missing from a build, `Cargo.lock` wasn't updated.

Python packages: edit `requirements.in`, then run `bazel run //:requirements`. `bazel test //:requirements_test` checks that the lock is up to date. It's tagged `manual` because it needs the network, so `bazel test //...` skips it; run it by hand after changing `requirements.in`.

npm packages: edit `package.json`, then run:

```sh
bazel run -- @pnpm//:pnpm --dir $PWD install --lockfile-only
```
