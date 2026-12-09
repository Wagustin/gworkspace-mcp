## Summary

Describe the change and why it is needed.

## Related issue

Fixes #

## Testing

Describe the `wiremock` or unit tests added or updated. Confirm that tests run offline without real Google credentials.

## Checklist

- [ ] `cargo fmt --check` passes
- [ ] `cargo clippy --all-targets -- -D warnings` passes
- [ ] `cargo test` passes
- [ ] `golden/tools_list.json` still matches all 131 tools in `src/tools/mod.rs`
- [ ] Intentional behavioral changes are documented in `docs/DIFFERENCES.md` (if applicable)
- [ ] No secrets, tokens, `credentials.json`, or personal data are included
