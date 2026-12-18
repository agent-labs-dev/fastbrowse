# Contributing

Thanks for looking at fastbrowse. Bug reports, eval failures and pull requests are all welcome. This page
covers what a change needs to be merged; [AGENTS.md](AGENTS.md) has the standing rules, invariants and house
style, and points to the architecture.

fastbrowse is in beta. Interfaces change without deprecation, and a change that makes the agent simpler or
more accurate beats one that keeps an old behaviour working.

## Before you start

- **Bugs:** open an issue with the task, the start page, the status the run ended with and, if you can, the
  step trace (`--json` prints it). A run that ends `budget_exceeded` on steps or answers wrongly is a bug report worth having.
- **Features and larger changes:** open an issue first, so we can agree on the approach before you spend
  time on it.
- **Security issues:** report them privately, as [SECURITY.md](SECURITY.md) describes, never in a public issue.

## Making a change

```sh
uv sync --all-extras
uv run pre-commit install
```

The pre-commit type check skips staged changes unrelated to Python. Python edits, deletions and typing
configuration changes still check the whole project without syncing its environment.
`uv run pre-commit run ty --all-files` checks it regardless of the staged changes.

`uv sync` builds the package's Rust core, `fastbrowse._native`, so it needs a Rust toolchain: install
[rustup](https://rustup.rs), and it reads the pinned version from `rust-toolchain.toml`.

The dev and test profiles keep line tables and no other debug info, so a backtrace still names its file and
line and `cargo test --workspace --no-run` compiles in about 40 s rather than 60 s. A debugger cannot read
values from that build; ask for them for one command when you need them:
`CARGO_PROFILE_DEV_DEBUG=2 cargo test -p fastbrowse-agent`.

The Rust suites run under `cargo nextest`, which schedules every test binary at once instead of one after
another: on four cores over the same 985 tests, `cargo test --workspace` took 382 s and
`cargo nextest run --workspace` 161 s. Install it once with `cargo install cargo-nextest --locked` (or see
[nextest's install page](https://get.nexte.st)), then `cargo nextest run --workspace`. `cargo test` still
works and is still the way to run one binary or one test by name. nextest does not run doctests, so the gate
runs `cargo test --workspace --doc` beside it.

Run the gate before you push. CI runs the same checks, and `main` requires them:

```sh
uv run ruff check . && uv run ruff format --check .
uv run ty check
uv run python scripts/changelog.py --check "$(uv version --short)"
uv run python scripts/npm_versions.py
uv run python scripts/no_slop.py
uv run python scripts/docs_sync.py
uv run vale sync && uv run vale README.md CHANGELOG.md AGENTS.md CONTRIBUTING.md docs skills src scripts tests
uv run python -m fastbrowse.evals.storage --manifest docs/results/evidence.manifest.json --check
uv run pytest -q
uv run python -m fastbrowse.evals.benchmarks --check-diff origin/main
uv run python -m fastbrowse.evals.publication --check-diff origin/main
npm ci --ignore-scripts && npm run check:browser
npm run generate:sdk && git diff --exit-code -- packages/sdk/src/protocol.ts
npm run check:sdk
go -C go generate ./... && git diff --exit-code -- go
test -z "$(gofmt -l go)" && go -C go vet ./...
FASTBROWSE_TEST_BINARY="$PWD/target/debug/fastbrowse" go -C go test -race ./...
python3 scripts/java_types.py && git diff --exit-code -- java
FASTBROWSE_TEST_BINARY="$PWD/target/debug/fastbrowse" mvn -B -f java/pom.xml verify
python3 scripts/dotnet_types.py && git diff --exit-code -- dotnet
(cd dotnet && FASTBROWSE_TEST_BINARY="$PWD/../target/debug/fastbrowse" dotnet test --solution Fastbrowse.slnx)
uv run actionlint
just rust
```

The JavaScript checks need Node.js 22 or newer. `npm run check:sdk` lints, type-checks and tests the SDK in
`packages/sdk`, and its tests start `fastbrowse serve` from the uv environment. The Go, Java and .NET tests run
against the binary from `cargo build -p fastbrowse-cli --features scripted`, and need Go, Java 17 or newer with
Maven, and .NET 10.

The protocol's messages are the types in `crates/fastbrowse-core/src/protocol.rs` and the models those use, and
`protocol/schema.json` is their JSON Schema. After changing one, run
`FASTBROWSE_UPDATE_GOLDEN=1 cargo test -p fastbrowse-core --test protocol_schema`, then `npm run generate:sdk`, which
writes the JavaScript SDK's types in `packages/sdk/src/protocol.ts` from the schema, and `go -C go generate ./...`,
which writes the Go client's in `go/protocol.go`, `python3 scripts/java_types.py`, which writes the Java client's
under `java/src/main/java/dev/agentlabs/fastbrowse/protocol`, and `python3 scripts/dotnet_types.py`, which writes the
.NET client's in `dotnet/src/Fastbrowse/Protocol.g.cs`, and commit them all. CI fails when
a committed file differs from what the types produce, and `tests/test_protocol_schema.py` fails when the Python
models in `src/fastbrowse/protocol.py` no longer describe the same schema.

The npm packages are published at the Python package's version, and the Rust crates and binary carry it too, as do
the Java client's jar and the .NET client. `scripts/npm_versions.py` fails
when `packages/sdk/package.json`, the `[workspace.package]` version in `Cargo.toml`, a crate's pin in
`[workspace.dependencies]`, the version in `java/pom.xml` or the one in `dotnet/src/Fastbrowse/Fastbrowse.csproj` holds
another number, and with `--write` sets them all from
`pyproject.toml`, along with the workspace's own entries in `Cargo.lock`. A crate that is published reaches no file
outside its own directory: `cargo package` in CI builds each one from what would be uploaded.

Add a line under `## [Unreleased]` in [CHANGELOG.md](CHANGELOG.md) for anything a user would notice, saying
what changed and why. The docs move with the code in the same PR: update the README, `docs/`,
`skills/fastbrowse/` or `packages/sdk/README.md` wherever they describe what you changed.
`scripts/docs_sync.py` fails the gate on a documented flag, setting, status, exit code or link the code does
not have.

## Changes to how the agent behaves

Unit tests cannot tell whether the agent still browses well, so a change to prompts, choices, recovery or
verification needs eval results in the PR, in this order:

1. Run `core` on `main` before changing anything. That is the baseline.
2. Make and iterate on the change against `dev` only.
3. Run `core` again on the finished change, and never tune against it.

The held-out suite this used to name is gone: Parallax moved its tasks into `dev`, so a dev task may be one the
fix was designed against. Say so in the PR when that is true.

Run these commands from `evals/`:

```sh
uv run fastbrowse-evals browser internal --arms fastbrowse --suite core --repeat 3
uv run fastbrowse-evals browser internal --arms fastbrowse --suite dev --repeat 3
```

Paste the pass counts, time and cost from the final `dev` run and both `core` runs. A handful of runs on one site shows the change can
help; the suites show it does not hurt elsewhere.

The agent must work on any site, so a rule written for one site, such as matching a label only Google uses,
will not be merged. Fix the general cause in the prompt, the choice or the check that failed.

The local and mock fixture suites drive a real browser, Jev and the LLM, so they run on a schedule and on demand
in `.github/workflows/evals.yml` rather than on every pull request. Run them yourself before a change to browsing
behaviour or to the fixtures:

```sh
just evals-local --suite local mock --repeat 3
```

The `replay` check replays every cassette in `bench/cassettes` with no model key and fails on any request a
cassette did not record. A cassette is the recorded questions and answers of one bench task, one file per exchange in
`bench/cassettes/<task>/exchanges/`, so a change to what the agent asks shows in the diff as the exchanges it adds.

When your change alters what the agent sends to Jev or the LLM, the check fails and names the tasks that missed.
On a pull request from a branch in this repository, a second workflow, `Cassette refill`, then does the rest:

1. It fills only the missed tasks with `bench fill`, in parallel jobs of at most eight tasks each, spending at most
   the repository variable `CASSETTE_REFILL_BUDGET` (1 dollar by default) across all of them.
2. If the fill stays within the cap, it commits the cassettes of every task that replays with no miss and passes its
   grade to your branch (a signed commit) and CI runs again on it. Pull the branch before you push anything else.
   A task the fill never reached, because a job was cut short, is left for the next CI run, which refills it.
3. Either way it posts one comment on the pull request with each task, its cost and why it failed, if it did.

It tries each head commit once, and never refills its own commit. If it rejects a fill, fix what the comment names
and push; that starts a new attempt. A maintainer can rerun it for a pull request from the Actions tab (`Cassette
refill`, with the pull request number). Select `retry` to resume a partial refill if its head has no replay result. A pull request from a fork
never gets the model key, so a maintainer refills
for it, or you do with your own key:

```sh
OPENROUTER_API_KEY=... uv run python -m fastbrowse.evals.bench fill --only TASK ...
```

A fill never records an error the provider returned (a rate limit, say). It shows the error to the agent, keeps
the cassette as it was, and the task fails, so run it again.

A published comparison figure has its own rule: it may only come from committed rows (`--publish`) at the task
versions they ran, with every physical attempt and its spend retained. See [docs/evals.md](docs/evals.md).

## Pull requests

- Keep one change per PR. The title is a conventional commit (`fix:`, `feat:`, `docs:`, `perf:`, `chore:`)
  and becomes the commit subject, since every PR is squash-merged.
- Sign every commit (`git commit -S`, or set `commit.gpgsign`) with a GPG or SSH key added to your GitHub
  account. `main` accepts only commits GitHub shows as Verified, so a PR with an unsigned commit cannot merge.
  [GitHub's guide](https://docs.github.com/en/authentication/managing-commit-signature-verification) covers
  the setup.
- CI on a first-time contributor's PR waits for a maintainer to approve it, so expect a short delay before
  checks appear.
- We aim to reply to every issue and PR within a few days: to merge, to ask for specific changes, or to close
  it with the reason.

A merged fix for a bug you reported, a feature you asked for, or code you wrote credits you by your GitHub
handle, in the changelog entry for that change and in [CREDITS.md](CREDITS.md).

By contributing you agree your work is released under the [MIT License](LICENSE).
