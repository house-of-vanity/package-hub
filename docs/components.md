# Application and component catalog

Package Hub separates the application a person installs from its independently
versioned components and the verified artifacts published by a source. The
existing release import, mirror, hash validation, storage manifests and native
WinGet identifiers remain authoritative. No artifact is re-mirrored for a bundle.

## Declarative contract

An explicit application in `applications` has a stable lowercase `id`, a `name`,
optional `description`/`icon_url`, a `primary_component`, and `components`. Each
component has its own relative `id`, `name`, optional description/icon and
`requires` (qualified application/component references). A requirement can set
`same_version: true` when matching component versions are necessary. Application
and component identities, unknown targets, duplicate references, unmapped
components and dependency cycles are validated when loading configuration.

A source can declare `application` and `component` to map its entire release to
a component. For a source that publishes multiple components,
`artifact_components` uses anchored `asset_pattern` and optional anchored
`tag_pattern` rules. `provides` lists the components in **one actual artifact**.
An artifact with more than one component is one bundle: multiple catalog views
link to the same verified file. `native_dependencies` optionally lists a
separately provided, declared dependency whose native packaging metadata already
implements the relation. It cannot reference an included component. An optional
`note` describes verified packaging behavior. A source's `install_methods` can
set relative `components` to scope a feed instruction; pattern-based methods are
checked against the component's actual artifacts. No platform is added to the
component from an unrelated installer.

Example (application and source snippets):

```json
{
  "id": "my-app",
  "name": "My application",
  "primary_component": "agent",
  "components": [
    {"id": "agent", "name": "Agent"},
    {"id": "ui", "name": "GUI", "requires": [
      {"application": "my-app", "component": "agent", "same_version": true}
    ]}
  ]
}
```

```json
{
  "repository": "example/my-app",
  "application": "my-app",
  "asset_patterns": ["^my-app-.*$"],
  "artifact_components": [
    {"asset_pattern": "^my-app-bundle-.*[.]zip$", "provides": ["agent", "ui"]},
    {"asset_pattern": "^my-app-agent-.*[.]deb$", "provides": ["agent"]},
    {"asset_pattern": "^my-app-gui-.*[.]deb$", "provides": ["ui"],
     "native_dependencies": [{"application": "my-app", "component": "agent"}]}
  ]
}
```

The last rule is valid **only if the DEB producer already declares the matching
Agent dependency**. This example describes metadata, not an instruction to
modify a package. If a rule does not match, or multiple rules match ambiguously,
without an explicit default component the artifact appears in an `Other files`
component with direct download only; no manager command or guessed dependency
is advertised. An explicit default `component` can map otherwise-unmatched
artifacts to a single known component.

## API, import and CI compatibility

`GET /api/v1/catalog` keeps `projects`, `releases`, `containers` and existing
instance counts for legacy clients. The additive `component_schema: 1` and
`applications` view contains application metadata, component identities,
`requires`, per-component `releases` (source repository, exact version, tag,
prerelease, links, real install methods), and artifact `provides`, `requires`
and optional `packaging_note`. Artifact requirements report the relationship
`bundled` (included in the file), `native` (separate component with verified
producer packaging dependency) or `external` (install through its own instructions).

Existing sources without mapping get one implicit application keyed by
repository and one `main` component. Legacy `depends_on` remains supported.
Stored manifests and caches need no migration or re-import: the component view
is derived on read from validated configuration and existing verified immutable
release records. The UI also accepts old catalogs without the component view.

The OIDC CI publication input remains `{repository, tag}`. A release workflow
continues publishing its exact existing files; the Package Hub operator declares
component mapping in the source configuration. CI does not need to publish
duplicate archives or invent package-manager fields. A future explicit
producer-side component manifest can be validated against this mapping before
allowing a change to the immutable import protocol.

## Current producer mappings

* **Tsunagi**: one application, Agent and GUI. Verified v2.0.1 build scripts
  publish agent packages for Arch, Debian/Ubuntu, generic Linux and FreeBSD.
  Windows installer (minimal Agent or full Agent+GUI), Windows ZIP, macOS ARM64
  archive, Linux x64 archive and Android APK provide both. Debian GUI package
  includes the agent and declares `Conflicts`, `Replaces`, `Provides`; do not
  install a separate agent alongside it. Arch v2 GUI package is tray-only and
  declares the exact native `tsunagi=epoch:version-release` dependency. The
  historical v1.0.3-rc1 Arch GUI bundled/replaced the agent instead; it is mapped
  separately. Future unknown packaging majors stay unclassified until reviewed.
  The existing WinGet installer is shared, not two invented identifiers.
* **Buddy**: one application; Platform, Dota 2 and Ravenswatch are independent
  components with separate releases/sources. Dota and Ravenswatch depend on
  Platform at runtime and are installed by Buddy's plugin manager. No synthetic
  Pacman/APT/WinGet dependencies or exact version equivalence are declared.
* Other sources remain a single component; containers retain their OCI model.

No producer packaging changes are required for these existing release semantics.
If a producer changes the native dependency or bundle contents, update the
corresponding artifact mapping and tests; do not fabricate dependency metadata.

## Rollout

1. Build and test the Package Hub image with this additive schema.
2. Deploy the updated service **before** switching to a configuration containing
   the new application/component fields: older versions use strict unknown-field
   rejection. Updating image and config atomically is also safe.
3. Verify the application view, native catalog and existing downloads. No
   OpenArtifact migration, CI re-publish or release re-upload is necessary.

## Verification

Run `cargo test --locked` for model, validation and legacy importer coverage.
Run `node --experimental-websocket tests/ui-smoke.cjs` for the legacy catalog
and repository setup, and append `--components` when running against the
component-aware local preview at port 8787 with a current catalog snapshot.
