# Contributing to Feather

Thanks for taking the time. Bug reports, fixes and ideas are all welcome.

## Reporting a bug

Open an issue and say what you did, what you expected and what happened instead. The
newest log in `%LOCALAPPDATA%\Feather\logs` usually says why something went wrong, so
please attach it. Logs include file paths, which contain your Windows username, so have a
look before you post one.

For anything that could put users at risk, don't open a public issue. See
[SECURITY.md](SECURITY.md).

## Building

You need Windows 10 or 11 and Rust 1.95 or newer. The Visual Studio Build Tools that
`rustup` asks for are enough; there is nothing else to install.

```
cargo build --release
```

The result is `target\release\feather.exe`.

## Before a pull request

CI runs these, so it saves a round trip to run them first:

```
cargo fmt --all
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

If your change touches capture, encoding, audio or hotkeys, please also try it in a real
game and say which one in the pull request. Tests can't cover what a graphics driver does.

## How the code is laid out

| Crate | What lives there |
| --- | --- |
| `feather-core` | Logic that doesn't need Windows: the rolling buffer, clip planning, MP4 writing and trimming, config, hotkey parsing. No `unsafe`, and most of the tests. |
| `feather-win` | Everything that calls Windows: capture, Direct3D, the encoders, audio, input, the tray. All `unsafe` code is here. |
| `feather-ui` | The window, built with Slint. |
| `feather` | The program: it ties the others together and runs the recorder. |
| `featherctl` | The command-line client. |

New logic should go in `feather-core` whenever it can be written without a Windows call,
because that is where it can be tested.

## Code style

- Clippy's pedantic lints are on and warnings fail the build. If a lint is wrong for a
  spot, use `#[expect(..., reason = "...")]` on the smallest item that needs it.
- Every `unsafe` block has a `// SAFETY:` comment saying why it is sound.
- No `unwrap()` outside tests. Return the error, or handle it where it happens.
- Comments explain why, not what. If the code needs a comment to say what it does, try
  renaming things first.
- Text the user sees is plain English, without jargon: "graphics card" rather than "GPU
  adapter".

## Dependencies

Adding a crate is fine when it earns its place. CI checks licenses and known
vulnerabilities with `cargo deny`; if a new crate's license isn't in `deny.toml`, say so
in the pull request.

## Releases

A maintainer updates `CHANGELOG.md`, sets the version in `Cargo.toml` and pushes a tag
like `v0.2.0`. The release workflow builds the download and drafts the release.

## License

Feather is licensed under the GNU General Public License, version 3 or later, with the
additional terms in [NOTICE](NOTICE). By sending a pull request you agree that your
contribution is offered under the same terms. New source files start with the same
three-line header as the existing ones.
