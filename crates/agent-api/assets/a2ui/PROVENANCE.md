# Vendored A2UI 1.0 artifacts

These files are unmodified copies of the A2UI specification published by the upstream `a2ui` project, vendored
so `surface.show` validates a template against the Basic Catalog without a network call at checkout or at run
time. Apache-2.0 (upstream `LICENSE`).

| file | upstream path | sha256 |
|---|---|---|
| `basic-v1.catalog.json` | `catalogs/basic/v1/catalog.json` | `d4ce11f8fff2da8d5fd0b2793db524f6aa7eef541eefb6fe2b71f0efc17cbfa9` |
| `v1_0.common-types.json` | `specification/v1_0/json/common_types.json` | `c4e78305be1de73eecb37f8179ba169730250611703683af291b18135a6430dc` |

- Upstream commit: `f30d0c1bf36cdb69e6ed3ed412c17737b7b8575f` (2026-12-01, "chore(release): prepare Dart, Swift,
  Python, and npm releases (#4485)"), from the checkout at
  `a2ui-renderers/swift/.build/checkouts/a2ui`.
- `catalogId` in `basic-v1.catalog.json` must equal `interaction::a2ui::CATALOG`
  (`https://a2ui.org/specification/v1_0/catalogs/basic/catalog.json`) and `protocolVersion` must be `1.0`; a unit
  test in `src/interaction/surface_template.rs` pins both, so a swapped file fails the build's tests.
- Never edit these files in place. To move the pin, replace the files, update this table and the test's expected
  hashes, and record why.
