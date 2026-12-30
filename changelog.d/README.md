# Changelog entries

Each PR adds one file here instead of editing `CHANGELOG.md`, so open PRs don't conflict with each other.

Name it `<issue number>-<slug>.md`, for example `565-changelog-fragments.md`. It holds the area heading, then one plain-language line ending in the PR number:

```markdown
### Project tooling
- Each PR adds its changelog line in its own file (#566).
```

Use a heading that `CHANGELOG.md` already has when one fits. `scripts/release.sh` groups the files by heading into the version entry and deletes them.
