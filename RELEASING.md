# Releasing

A release is made from one commit of `main` on a branch of its own. Later merges go into the
next one. Nothing is published until the maintainer has confirmed that commit with a passkey.

1. `start-release.yml` takes the newest commit on `main` whose `final` check passed, sets the
   versions with `scripts/prepare-release`, pushes `release/<version>` and opens a pull request.
2. It starts `release-plz.yml` on `main`, which tests exactly that commit, builds the binaries
   and crates without any credentials, writes the notes, and has Claude review the changes for
   obvious malware. The review only informs.
3. The maintainer confirms the commit on <https://releases.jdx.dev>. Every job that signs or
   publishes is in the environment `release`, which waits for this. One confirmation covers them
   all for 24 hours.
4. The packslip is signed and everything is attached to a draft. Then the crates go to crates.io,
   and the GitHub release is published, which makes the tag.
5. The release pull request is merged back into `main` with a merge commit.

The steps come from [communique](https://communique.jdx.dev)'s actions. release-plz isn't used.

## Cadence

`start-release.yml` runs daily at 10:00 UTC and starts a release only if **both** hold:

- the last release is at least **6.5 days** old (`every = "7d"`, minus half a day), and
- at least one tested `fix:` or `feat:` commit has landed since

Both are set under `[release]` in `communique.toml`. Docs, CI and chore commits therefore
accumulate without producing a release. By hand, a release starts whenever a file of a crate has
changed:

```sh
gh workflow run start-release.yml -R jdx/tak
```

`-f dry-run=true` only shows the version and the changed files in the log.

## Versions

| crate | version | what it is |
|---|---|---|
| `tak-cli` | The version of the release, with the tag `vX.Y.Z`. | The binary. Named `tak-cli` because bare `tak` on crates.io is a dormant 2016 board-game implementation — the same workaround as `usage-cli` and `pitchfork-cli`. The installed binary is `tak`. |
| `asset-picker` | Its own. It only rises when a file in `crates/asset-picker` changed since the release that published the present one. No tag since 0.0.2. | The release-asset selection library. Its changelog is in its folder. |

A new `asset-picker` always comes with a new `tak-cli`, which depends on exactly that version.
`release-plz.yml` asks crates.io about every crate of the workspace and publishes each version
that is missing there, so none can stay behind unnoticed.

In 0.0.x, every change raises the last number. `scripts/prepare-release` stops with an error
after 0.0.x: decide then how features and breaking changes count.

## Rules

- **Never merge, squash, rebase or force-push a release pull request by hand.** The tag has to
  stay in `main`'s history.
- **Don't push a branch called `release`.** Git can't store it next to `release/<version>`, so no
  release could start.
- **Keep the names `release-plz.yml` and `release.yml`.** crates.io accepts the crates only from
  the first. Installers such as mise remember that the second, on `main`, signed the packslip and
  the attestations.
- **Don't compile anything in a job that can sign, publish or push.** Build scripts of
  dependencies would run next to its credentials.
- **Keep the file names of the release.** `tak-action`, mise and `tak backfill` look for
  `tak-<target>.tar.gz` or `.zip`, and `tak-action` checks them against `SHA256SUMS`.

## When something goes wrong

**A check failed, or a fix has to go in before the release is out:** merge the fix into `main`,
wait for `final`, reject the waiting run on the release site, and replace the release:

```sh
gh workflow run start-release.yml -R jdx/tak -f replace=true
```

**A run stopped halfway:** repeat its failed jobs. What is public already isn't published twice.
A release can't be replaced anymore once its first crate went out.

**Merging back failed because of a conflict:** the release is out all the same. Merge `main` into
the release branch, resolve the conflict, push, and start `release-plz.yml` again with that
branch. It only tests and merges then.

**To give up on a release:** reject it on the release site and close its pull request.

## Trying the build

```sh
gh workflow run release.yml -R jdx/tak --ref my-branch
```

builds all files from that branch and checks the completions. It signs and uploads nothing to a
release.

## Credentials

crates.io uses trusted publishing: a job gets a token for a few minutes if it runs in
`release-plz.yml` of `jdx/tak`, in the environment `release`. **Renaming that workflow breaks
publishing.** The packslip is signed with the identity of `release.yml`, without a key.

One secret is stored:

| secret | used by | why |
|---|---|---|
| `RELEASE_PLZ_TOKEN` | `start-release.yml`, `release-plz.yml` and the dependency updates | A token with `contents: write` and `pull-requests: write`. Events raised by the built-in `GITHUB_TOKEN` don't start other workflows, so neither CI on the release pull request nor the comments on fixed issues would run. |

communique signs in to Claude through GitHub OIDC, with the repository variables
`ANTHROPIC_FEDERATION_RULE_ID` and `ANTHROPIC_ORGANIZATION_ID`. That only works in
`release-plz.yml` on `main`. Without release notes, nothing is published: repeat the failed job.
Tone and project context for them are in `communique.toml`.

## Targets

Seven targets. musl is not only about portability: `tak backfill` runs inside slim containers,
and a static binary needs no libc to match.

```
x86_64-unknown-linux-gnu     aarch64-apple-darwin
x86_64-unknown-linux-musl    x86_64-pc-windows-msvc
aarch64-unknown-linux-gnu    aarch64-pc-windows-msvc
aarch64-unknown-linux-musl
```

macOS is Apple Silicon only. Intel Macs are not a target we publish for.

`SHA256SUMS` is attached alongside. `tak backfill` skips checksum sidecars when choosing an
asset, so this costs nothing downstream.
