# Developing

## Checks

    cargo fmt --check
    cargo clippy --all-targets -- -D warnings
    cargo test                                             # simulated devices, Apple's effects, no hardware needed

These use real hardware or a plugin that you have to buy, so they do not run by themselves:

    cargo test --release --test plugin -- --ignored        # needs SoundID Reference and a saved state
    LOWLINE_LOOP="My Interface,1,11" cargo test --release --test device -- --ignored
    LOWLINE_DEVICE="My Interface" cargo test --release --test tray -- --ignored

For `device`, the interface must loop its outputs 1 and 2 back to two inputs, here 11 and 12. It plays quiet test sounds and
changes the sample rate for a moment. `tray` runs the real program and clicks through its menu. The heads of the files in
`tests` tell more.

Measure latency and dropouts with the program on the internal disk: loading code from a slow external drive looks like a fault
of the audio engine.

## Signing

macOS ties the microphone permission to the signature. `scripts/bundle.sh` uses an Apple Development certificate from
the keychain if there is one, and then the permission survives a new build. Without one it signs ad hoc, and after each build
you have to remove Lowline from System Settings, Privacy & Security, Microphone, and allow it again.

Releases are signed with a Developer ID certificate and notarised by Apple. `release.yml` needs these in the repository:

| | |
|---|---|
| `SIGNING_P12` (base64), `SIGNING_PASSWORD` | the certificate "Developer ID Application" with its key and Apple's intermediate certificate |
| `NOTARY_KEY` (base64), `NOTARY_KEY_ID`, `NOTARY_ISSUER_ID` | a team key for the App Store Connect API |
| `APPLE_TEAM_ID` (a variable, not a secret) | the team that has to have signed the app |

When the certificate ends, releases that are out go on working, and a new one of the same team takes its place. The permission
stays, because macOS looks at the team. Version 0.1.0 was signed with a certificate of its own.

Every build has the hardened runtime. The exceptions in `assets/Lowline.entitlements` let plugins of other developers load. SoundID
Reference was tested with them: its filter is the same, and its window opens.

## Release

1. Set the version in `Cargo.toml`, run `cargo check` so that `Cargo.lock` follows, and commit both.
2. Tag it with the notes for the release as the message, and push: `git tag -a v0.1.1 && git push origin main v0.1.1`.
   The workflow `release.yml` runs all checks, builds and signs the app and publishes it.
3. Put the version and the `sha256` from the release into `Casks/lowline.rb` in
   [hollarob/homebrew-tap](https://github.com/hollarob/homebrew-tap).

The icon is drawn in `assets/icon.svg`. `assets/Lowline.icns` is made from it with `iconutil`.
