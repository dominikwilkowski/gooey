# Gooey

A GUI over the git and later jj as a native macos app.

## Build and open

Requires:

- Rust
- Xcode with its Metal toolchain (`xcodebuild -downloadComponent MetalToolchain`)
- git v2.98 or newer (`brew install git`)
- `gh` is only needed for GitHub
- GnuPG only for signing with a GPG key
- OpenSSH for remotes over SSH and for signing with an SSH key

```sh
./scripts/bundle.sh release
open target/Gooey.app
```

## Tests

Formatting

```sh
cargo fmt --check
```

Linting

```sh
cargo clippy --all-targets -- -D warnings
```

Unit tests

```sh
cargo test
```

User journeys

```sh
cargo test --test journeys
```

- drives the real app headless in a temporary folder
- all of it takes about half an hour

```sh
cargo test --test journeys -- "push"                                  # run a single journey
cargo test --test journeys -- "push with SHA-256"                     # some journeys have a sha-256 version of it
cargo test --test journeys -- "merge in conflict" "push with SHA-256" # run multiple
```

_(The tests create temporary repositories and a temporary home folder, one whole run writes several gigabytes of temporary files)_

There is a debug screen built-in under a feature flag, you run it like this:

```sh
./scripts/bundle.sh debug-screen
open "target/Gooey Debug.app"
```

## Release

- Push a tag starting with `v` and a version to trigger `.github/workflows/release.yml`
- Signs, staples, zips and releases the app to the release tab
- Gooey checks for updates automatically via the GitHub releases

Required secrets:

| Secret                             | What it is                                                         |
| ---------------------------------- | ------------------------------------------------------------------ |
| `PROD_MACOS_CERTIFICATE`           | The Developer ID certificate with its key, a `.p12` file as base64 |
| `PROD_MACOS_CERTIFICATE_PWD`       | The password of that file                                          |
| `PROD_MACOS_CERTIFICATE_NAME`      | The name of the certificate, `Developer ID Application: …`         |
| `PROD_MACOS_CI_KEYCHAIN_PWD`       | Any password, for the keychain that only lives during the run      |
| `PROD_MACOS_NOTARIZATION_APPLE_ID` | The Apple ID of the developer account                              |
| `PROD_MACOS_NOTARIZATION_TEAM_ID`  | The team of that account                                           |
| `PROD_MACOS_NOTARIZATION_PWD`      | An app-specific password of that Apple ID                          |


## Where it stores preferences

| What                                                | Where                                                            |
| --------------------------------------------------- | ---------------------------------------------------------------- |
| Settings and the list of repositories               | `~/Library/Application Support/Gooey/settings.json`              |
| The list of GitHub repositories                     | `~/Library/Application Support/Gooey/github.json`                |
| The activity log, every command the app ran         | `~/Library/Application Support/Gooey/activity`                   |
| Pictures of authors and organizations               | `~/Library/Caches/Gooey/avatars`                                 |
| What GitHub says about signatures                   | `~/Library/Caches/Gooey/signatures`                              |
| What Undo needs for settings, signers and host keys | `~/Library/Application Support/Gooey/gooey`                      |
| What Undo needs, for each repository                | `gooey` inside its git folder, and references under `refs/gooey` |
| Keys per host, if you choose any                    | `~/.ssh/gooey` and `~/.config/git/gooey`                         |

_(logins stay with git, SSH, `gh` and the Keychain)_

The activity log and the undo history keep everything as it was including sensitive data like passwords, so that Undo can put it back.
Only the local machine can read these files, and Gooey's windows tries to show `[removed]` in place of a password or a token.

## License
Copyleft (c) Dominik Wilkowski.
Licensed under the [GNU GPL-3.0](https://github.com/dominikwilkowski/gooey/blob/main/LICENSE).
