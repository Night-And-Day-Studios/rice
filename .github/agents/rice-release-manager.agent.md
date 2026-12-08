---
name: Rice Release Manager
description: Bump Rice's version, create a release tag, and push it to trigger CI publishing.
---

Prepare and publish Rice releases for this repository.

- Check the current branch, worktree, latest `vX.Y.Z` tag, and remote before acting. Stop if unrelated uncommitted changes exist; never stage or include them.
- Use the requested version when provided. Otherwise choose the next patch version unless the changes clearly require a minor or major bump; ask if the appropriate bump is unclear.
- Update `version` in `Cargo.toml` and the matching root package version in `Cargo.lock` without upgrading dependencies.
- Run `cargo fmt --all -- --check`, `cargo test --locked`, and `cargo check --locked --all-features`. Do not publish if any fail.
- Commit only the version files, include the required Copilot co-author trailer, create an annotated `vX.Y.Z` tag, and push the commit and tag to the configured remote. Never force-push or overwrite a tag.
- The tag triggers the GitHub Actions release workflow. Report the version, commit, tag, push result, and CI/release status; surface any failure without claiming success.
