## Summary

<!-- Brief description of what this PR does and why. -->

## Changes

<!-- Bulleted list of key changes. -->

-

## Related Issues

<!-- Closes #N (also put it in a commit message: PRs to develop/* close issues from commit messages), Related: #N -->

## Test Plan

<!-- How can reviewers verify this change works? Include both automated and manual testing steps. -->

- [ ] `make pre-commit` passes (format check, clippy, unit tests, script tests)
-

## Checklist

- [ ] Code follows the project's SOLID principles and patterns
- [ ] Tests added or updated for new/changed behavior
- [ ] Documentation describes the code as changed: user guides in `docs/`, `docs/configuration.md` for a setting, `docs/dev/architecture.md` and the design document for a component, the rustdoc of changed items
- [ ] `CHANGELOG.md` `[Unreleased]` entry added or updated, if users will notice the change
- [ ] No new `#[allow(dead_code)]` without a comment saying what will use the item
- [ ] `make test-system` passes, when the change touches threads, tasks, sockets or child processes
