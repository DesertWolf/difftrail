# Contributing to difftrail

Thanks for wanting to help! difftrail is a small project, so every bug report,
idea and pull request makes a real difference.

## Reporting bugs and asking for features

Open an [issue](https://github.com/DesertWolf/difftrail/issues/new/choose) and
pick **Bug report** or **Feature request**. For bugs, the output of
`difftrail --version`, your operating system and your terminal app help a lot.

Please don't paste secrets, private code or private file paths into an issue.

## Building and testing

You need [Rust](https://rustup.rs) (stable).

```sh
git clone https://github.com/DesertWolf/difftrail
cd difftrail
cargo test
cargo run -- path/to/some/project
```

While the full-screen view is up, difftrail can't print anything (it would
scramble the screen). To see what's going on inside, run it with
`--debug-log difftrail.log` and read that file, or use `--log` mode.

## Making a change

1. Fork the repo and make a branch for your change.
2. Keep the change focused on one thing. Small pull requests are much easier
   to review.
3. Add or update tests when you change behavior, and run `cargo test`.
4. Run `cargo fmt` so the code style stays consistent.
5. Update the README if you add a key or an option, and add a line under
   **Unreleased** in [CHANGELOG.md](CHANGELOG.md).
6. Open a pull request that says what changed and why.

CI runs the tests on macOS, Linux and Windows for every pull request, so it's
fine if you can only test on one of them.

The code is written to be easy to read for people new to Rust: plain names,
short comments explaining *why*, and no clever tricks where a simple loop will
do. Please keep it that way.

## Releases

Releases are made by the maintainer from `main`; the steps are in
[RELEASING.md](RELEASING.md).

## License

By contributing, you agree that your contributions are licensed under the
[MIT License](LICENSE), like the rest of difftrail.
