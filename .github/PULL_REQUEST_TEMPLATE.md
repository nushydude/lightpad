## Summary

<!-- Describe what changed and why. -->

## Verification

- [ ] `node scripts/bump-version.mjs --check`
- [ ] `node scripts/backlog.js check`
- [ ] `node --test test/backlog.test.js`
- [ ] `cargo fmt --all -- --check`
- [ ] `cargo clippy --locked --all-targets -- -D warnings`
- [ ] `cargo test --locked`
- [ ] `cargo build --release --locked`

## Definition of Done (Documentation & Architecture)

- [ ] Updated `README.md` for any user-facing behavior, menu, shortcut, or setup changes
- [ ] Added or refreshed screenshots in `docs/screenshots/` and `README.md` for any UI, chrome, or user-visible feature changes (or confirmed none needed)
- [ ] Updated `docs/ARCHITECTURE.md` and architecture diagrams if modules, dataflows, or OS integrations changed
- [ ] Added or updated an ADR in `docs/adr/` for notable architectural or design decisions (or confirmed none needed)
