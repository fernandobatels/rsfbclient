# Contributing to rsfbclient

This GitHub repository is the main place for discussion, through issues and pull requests.

## Making changes

### Pull request or issue?
* You don't need to open an issue before sending a pull request, not even for larger changes that modify the API or the architecture. The discussion can happen directly in the PR.
* Issues are still welcome for reporting bugs or suggesting ideas you don't plan to implement yourself. If appropriate, link to existing resources that may be useful.

### In all cases
* PRs must pass the automated checks and be formatted with `cargo fmt --all` (see [GitHub workflow](#github-workflow)).
* Check the existing documentation, issues and PRs before proposing something new.
* This repository holds several crates. Very drastic changes may fit better in a separate crate or behind a feature gate.
* You may be asked to write or adjust tests. We will help where we can (see [Testing](#testing)).

### Keep commits short and small
* Commits must be short: each one should be quick to review, ideally fitting in a single review sitting. Avoid giant commits.
* Each commit should hold one logical change that can be reviewed and understood on its own.
* Split big work into a sequence of smaller commits (e.g. move files in one commit, change behavior in another), and keep refactors separate from functional changes.

### Stacked pull requests
* Use stacked PRs whenever possible: break large work into a chain of smaller PRs, each one based on the branch of the previous one, so they can be reviewed and merged in order.
* This is especially important when you open several PRs at the same time. If they depend on each other, stack them instead of sending independent PRs that repeat the same commits, and mention the order in each PR description.

### AI-assisted contributions
* Contributions written with the help of AI tools are accepted, but commits and PRs must not carry AI banners or tool stamps (e.g. "Generated with ...", session links or similar footers).
* Crediting the tool with a `Co-Authored-By:` trailer in the commit message is fine.
* You are responsible for the code you submit: review it, understand it and make sure it passes the tests.

### API design
Read [API_DESIGN.md](API_DESIGN.md) before changing the public API. In short: rsfbclient is not a 1:1 mapping of the fbclient API, but an organized Rust client on top of it, and new code is expected to follow the patterns documented there.

### Commit messages
* Header: one short line summarizing the change.
* Body: wrapped at about 74 columns, explaining **why** the change was made, not only what changed. Reviewers and your future self can read the diff, but not the reasoning behind it.
* Lists or per-file notes in the body are welcome when they make the change clearer.

## GitHub workflow
Every pull request runs GitHub Actions that:
* Check that formatting matches `cargo fmt --all`.
* Run the tests declared at the bottom of `rsfbclient/src/tests/mod.rs` (and the tests of the other crates) against several platforms and Firebird versions.

## Testing
* Install a Firebird server and create an empty database named `test.fdb`.
* Run the tests with `cargo test -p rsfbclient -- --test-threads 1`.
* Every change must come with tests: new features, bug fixes and refactors alike. Add unit tests for the new or changed behavior, and make sure the existing tests still pass. A PR without tests will be asked to add them before review.

The tests share the same database, so running them in parallel makes concurrent transactions compete for resources (e.g. dropping a table locked by another test). Plain `cargo test` may fail for that reason; the single-thread command above is the same one used by CI.

## Supported use cases
This crate is mostly geared towards applications that use Firebird, often while migrating from older stacks. If you have other use cases in mind, please let us know.

## Notes for those coming from other programming languages
Firebird users often also work with C#, Pascal variants, Java or C++, and possibly with older versions of the database. Your knowledge about Firebird is very welcome: even if you aren't comfortable writing Rust yet, you can help with documentation about Firebird internals, which is hard to find.

## Notes for non-English speakers
Firebird is widely used where English is not an official language, and many contributors are from Brazil. There is interest in translating resources around this crate, especially to Portuguese. Rust's documentation tooling does not support localization easily, so if you have suggestions or want to help with manual translation, please let us know.
