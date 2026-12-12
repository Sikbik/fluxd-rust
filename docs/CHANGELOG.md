# Versioning and Changelog Guide

`VERSION` and `CHANGELOG.md` at the repository root track every release shipped to `main`, and every change queued on `development` for the next release.

## How Versioning Works

- `VERSION` holds a single `MAJOR.MINOR.PATCH` number (for example `0.2.0`). Keep the project under `1.0.0` until a general 1.0 release.
- Workspace `[workspace.package].version` in `Cargo.toml` (inherited via `version.workspace = true` across every crate) and workspace package versions in `Cargo.lock` stay synchronized with `VERSION` automatically via `changelog.py bump` and are validated by `changelog.py check` so CLI banners, the TUI, Electrum, and P2P user agents always report the active release version.
- **Pre-1.0 bumps:**
  - `0.MINOR.0` (minor bump): new user-facing capabilities, CLI commands, RPC surfaces, or major TUI/protocol upgrades.
  - `0.MINOR.PATCH` (patch bump): bug fixes, performance improvements, security hardening, or maintenance updates with no major new features.
- **Lifecycle across `development` and `main`:**
  1. Right after `development` merges into `main`, both branches hold the same `VERSION`.
  2. The first pull request merged into `development` after a release bumps `VERSION` and opens the new release section at the top of `CHANGELOG.md`.
  3. Every later pull request into `development` adds or updates at least one bullet under that top section. If an unreleased patch section (for example `0.1.1`) later picks up a user-facing feature before reaching `main`, promote it in place to the next minor version (`0.2.0`) in both `VERSION` and the top heading of `CHANGELOG.md`.
  4. Maintenance and cleanup pull requests on `development` also add a short, plain-English bullet under `### Updated` or `### Fixed`.
  5. Before opening the `development -> main` release pull request, polish the top release entry, update its date to the release day, and confirm `VERSION` is strictly greater than `main`'s `VERSION`.
  6. When `development` merges into `main`, `.github/workflows/release-tag.yml` validates `VERSION` and `CHANGELOG.md` and prepares a draft release. All three native builds and the [Linux parity check](RELEASE_PARITY.md) must pass before the workflow attests and attaches the archives. Publishing the draft creates tag `v<VERSION>`. A rerun for the same published release leaves its assets alone.

## Authoring Style

Write release notes for node operators, FluxNode owners, and wallet users in clear, direct prose:

- Use short, plain sentences stating what an operator can now do, what changed on screen, or what stopped going wrong.
- Avoid em dashes, en dashes, and spaced `--` dashes; use commas, periods, or plain hyphens in compound words (`two-factor`, `zero-fork`, `drop-in`).
- Avoid marketing buzzwords and filler (such as `seamless`, `streamline`, `empower`, `elevate`, `robust`, `holistic`, `cutting-edge`, `game-changing`, `revolutionize`, `supercharge`).
- Avoid internal engineering references such as PR numbers, commit hashes, CI workflow names, or internal crate names.
- Do not include emojis or placeholder tokens (`TODO`, `TBD`, `WIP`).

## Format

```markdown
# Changelog

## [0.2.0] - 2026-12-15 - Short Release Title

Version 0.2.0 summarizes the release in one or two plain sentences for node operators.

### Added

- **Area:** Plain-English description of a new capability.

### Updated

- **Area:** Plain-English description of an improvement or change.

### Fixed

- **Area:** Plain-English description of a problem that was fixed.
```

Rules enforced by CI:

- Headings use `## [X.Y.Z] - YYYY-MM-DD - Short Title` with valid ISO dates in non-increasing order and strictly descending SemVer numbers.
- The top heading version matches `VERSION`, `[workspace.package].version` in `Cargo.toml`, every workspace crate version, and workspace package entries in `Cargo.lock`.
- Every release has a summary paragraph and at least one subsection from `### Added`, `### Updated`, `### Fixed`, `### Removed` (in that order, no duplicates, no empty sections).
- On pull requests into `development`, CI verifies that `VERSION` is ahead of `main`, only one unreleased section exists above `main`, already-shipped release notes remain identical to `main`, and the top section adds or updates at least one bullet compared to `development`.
- On pull requests into `main`, CI verifies that the PR comes from `development`, `VERSION` is strictly greater than `main`, only one unreleased section exists above `main`, and shipped release notes remain unchanged.

## Commands

Run from the repository root:

```sh
# Check whether development is ahead of main or needs a version bump
python3 tools/changelog/changelog.py status

# Bump VERSION and open (or promote in place) the top section in CHANGELOG.md
python3 tools/changelog/changelog.py bump minor --title "Short Release Title"
python3 tools/changelog/changelog.py bump patch --title "Short Fix Title"

# Validate VERSION and CHANGELOG.md locally against origin/development and origin/main
git fetch origin development main
python3 tools/changelog/changelog.py check --base-ref origin/development --notify-main-ref origin/main --require-entry

# List commits on the current branch not yet on main
python3 tools/changelog/changelog.py unreleased-prs

# Preview the exact GitHub Release title and body for the current version
python3 tools/changelog/changelog.py extract --format json
```
