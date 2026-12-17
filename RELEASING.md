# Releasing Rewind

Releases are built by GitHub Actions (`.github/workflows/release.yml`, made by
[dist](https://github.com/axodotdev/cargo-dist)). You push a version tag and
GitHub builds everything and makes the release page.

## One-time setup (do these once)

1. **Make the Homebrew tap repo.** On GitHub, create a new **public** repo named
   `homebrew-tap` under DesertWolf, ticking "Add a README file".
   (`brew install DesertWolf/tap/rewind` looks for exactly that name.)
2. **Make a token so the release job can write to the tap.**
   GitHub > your picture > Settings > **Credentials** >
   **Fine-grained personal access tokens** > **Generate new token**
   (or go straight to https://github.com/settings/personal-access-tokens/new).
   - Token name: anything, e.g. `rewind homebrew tap`
   - Expiration: your choice. When it runs out, releases stop updating
     Homebrew until you make a new token and update the secret.
   - Repository access: *Only select repositories* > `homebrew-tap`
     (the repo from step 1 must exist first)
   - Permissions: *Contents* > *Read and write*
   - Click *Generate token* and copy it (you only see it once).
3. **Save the token as a secret on this repo.** `rewind` repo > Settings >
   Secrets and variables > Actions > New repository secret.
   Name: `HOMEBREW_TAP_TOKEN`, value: the token.
4. **(Later, for crates.io)** Log in at https://crates.io with GitHub, go to
   Account Settings > API Tokens, make a token, then on your Mac run
   `cargo login` and paste it.

## Every release

1. Bump `version` in `Cargo.toml` (for example `0.1.0` to `0.2.0`).
2. Run `cargo build` so `Cargo.lock` picks up the new version.
3. Commit, then tag and push:

   ```sh
   git commit -am "Release 0.2.0"
   git tag v0.2.0
   git push && git push --tags
   ```

4. Watch the **Actions** tab. When it's green, the release page has:
   - Mac and Linux downloads (`.tar.xz`, Apple Silicon + Intel, x86_64 + ARM Linux)
   - a Windows download (`.zip`, x86_64)
   - `rewind-tui-installer.sh` (the `curl ... | sh` installer for Mac/Linux)
   - `rewind-tui-installer.ps1` (the PowerShell installer for Windows)
   - `rewind_amd64.deb` (Debian/Ubuntu)
   - and the Homebrew formula is pushed to `DesertWolf/homebrew-tap`.

   To check it on your Mac: `brew upgrade DesertWolf/tap/rewind && rewind --version`.
   Always use the full `DesertWolf/tap/rewind` name: a plain `rewind` means
   an unrelated Homebrew app with the same name.
5. **(Optional) crates.io:** `cargo publish` on your Mac. A version can never be
   re-uploaded or deleted from crates.io, only "yanked", so double check first.

## Trying it before tagging

- `dist plan` lists what a release would contain.
- `cargo deb` builds the .deb locally (Linux only; needs `cargo install cargo-deb`).
- Opening a pull request runs the release workflow in "dry run" mode: it builds
  everything but publishes nothing.

## Changing the setup

Edit `dist-workspace.toml` (or `[package.metadata.dist]` in `Cargo.toml`) and
run `dist generate` to rewrite the workflow file. Don't hand-edit
`release.yml`; dist would overwrite it.
