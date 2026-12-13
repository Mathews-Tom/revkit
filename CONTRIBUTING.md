# Contribute to Revkit

For a review behavior change, use the [contributor guide](explainers/contribute.html) to find the owning code, tests, and affected outputs. Follow the [release procedure](docs/releasing.md) for signing, qualification, and publication.

## Release checklist

### Before publication: refresh the explainer (required)

- [ ] In every release-prep PR, review both [Use Revkit](explainers/overview.html#use) and [Develop Revkit](explainers/overview.html#develop) against the candidate's CLI help, implementation, and integration tests. Update affected commands, example output, support boundaries (including released, unreleased, deprecated, live, and import-only behavior), and implementation walkthroughs.
- [ ] In `explainers/guide.json`, record the release version and the full commit whose code and tests the guide cites. Pin the committed code-bearing candidate before the docs-only guide refresh. Confirm the final release candidate has the same `Cargo.toml`, `Cargo.lock`, `src/`, and `tests/` as that pin. Use `releaseStatus: "candidate"` and `releaseRevision: null` until the tag is published.
- [ ] Follow the [regeneration instructions](explainers/contribute.html#regenerate). Run the worked fixture against the candidate binary, regenerate and commit the captured output and all generated HTML, then run both `--check` commands. Block publication on a failed fixture, broken internal link, stale generated page, or invalid pinned citation. Open `explainers/overview.html` from disk and spot-check both routes and their deep links.

### After publication

- [ ] Confirm the [guide link in the README](README.md) is reachable and `explainers/overview.html` identifies the released tag. Compare the tag's peeled commit to the tested candidate and confirm the guide's source pin still matches the shipped code. Update the guide on `main` to `releaseStatus: "released"` and record the full peeled tag commit in `releaseRevision` if it still records a candidate snapshot; regenerate, without moving the tag.
