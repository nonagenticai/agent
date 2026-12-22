# Contributing to Agent

Thanks for your interest in Agent. Contributions of every size are welcome —
bug reports, documentation fixes, and code.

By participating you agree to the [Code of Conduct](CODE_OF_CONDUCT.md).

## Ground rules

- **Open an issue before a large change.** It saves you writing code that will not be merged.
- **One concern per pull request.** A feature and a refactor belong in two PRs.
- **Keep the tree green.** If a check fails, say so in the PR rather than working around it.
- **No credentials, ever.** Not in code, tests, fixtures, CI, or commit messages.

## Development setup

```bash
git clone https://github.com/nonagenticai/agent.git
cd agent
```

Local Rust compilation is retired in this project: do not run a compiling `cargo` command
(`build`, `check`, `clippy`, `test`, `run`) locally. The compile and lint verdict is the
repository's GitHub-hosted `preflight.yml`:

```bash
gh workflow run preflight.yml --ref <branch>
```

## Tests and lint

The local gates compile nothing and are run by the git hooks:

```bash
cargo fmt --all -- --check
cargo metadata --locked --format-version 1
actionlint
```

The compile and lint verdict comes from `preflight.yml` and the test suite runs in CI
(`.github/workflows/ci-public.yml`) against live PostgreSQL 19 and Redis. See
[docs/runbooks/local-rust-development.md](docs/runbooks/local-rust-development.md) for the full
workflow; a green CI run on the latest head is the gate before merge.

## Branches and commits

Branch names: `feat/`, `fix/`, `docs/`, `chore/`, `ci/` — for example `fix/retry-on-502`.

Commit messages follow `type(scope): summary` in the imperative mood, for example
`fix(api): reject an empty tenant header`.

This project uses the [Developer Certificate of Origin](https://developercertificate.org).
Sign off every commit:

```bash
git commit -s -m "fix(api): reject an empty tenant header"
```

## Pull requests

- Describe the problem before the solution.
- Link the issue it closes, if there is one.
- Add or update tests for behaviour changes.
- A maintainer reviews every PR. First-time contributors and fork PRs need approval
  before CI runs — that is a GitHub default, not a comment on your patch.

## Reporting a security issue

Do **not** open a public issue. See [SECURITY.md](SECURITY.md).

## License

By contributing you agree that your contribution is licensed under Apache-2.0, as
described in [LICENSE](LICENSE).
