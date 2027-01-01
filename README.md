# Package Hub

A small Rust service that turns explicitly selected release assets into a public
download catalog and a native WinGet REST source. OpenArtifact stores the bytes
and authoritative catalog; no database or separate Windows indexing runner is
required. The browser is a read-only view.

## Run

Build with stable Rust (toolchain 1.100.0 used by CI):

    cargo build --locked
    PACKAGE_HUB_CONFIG=./config.json cargo run --locked

Validate a configuration without starting the service or making network calls using cargo run --locked -- --check-config.

Container listens on port 8080. Mount a JSON ConfigMap at
/etc/package-hub/config.json and set PACKAGE_HUB_CONFIG to its path. Mount a
writable disposable directory at /data for downloaded temporary files and the
local catalog cache. Set OPENARTIFACT_TOKEN_FILE to a mounted secret file; the
contents are read on each import. OPENARTIFACT_TOKEN is an optional environment
fallback. No token is needed to start the web/health endpoints. With no token
existing mirrors remain readable but new publication fails and is retried.
Use one replica/Recreate; the service serializes writers within the process.
Do not use multiple concurrent writers to the same catalog.

### Config

Example source, with GitHub release download allowlist and native Windows
installer metadata:

    {
      "listen": "0.0.0.0:8080",
      "public_base_url": "https://pkg.hexor.cy",
      "state_dir": "/data",
      "poll_interval_secs": 300,
      "max_asset_bytes": 2147483648,
      "history_pages": 10,
      "storage": {
        "base_url": "https://repo.hexor.cy/repos/raw/binaries",
        "prefix": "package-hub"
      },
      "sources": [{
        "repository": "house-of-vanity/tsunagi",
        "name": "Tsunagi",
        "forge": "github",
        "import_history": false,
        "asset_patterns": ["^tsunagi-setup-.*-x86_64\\.exe$"],
        "winget": {
          "identifier": "Hexor.Tsunagi",
          "name": "Tsunagi",
          "publisher": "Hexor",
          "license": "WTFPL",
          "architecture": "x64",
          "installer_type": "inno",
          "installer_pattern": "^tsunagi-setup-.*-x86_64\\.exe$",
          "product_code": "{F635E5DD-250D-499F-B0B3-AFC7CC64A15D}_is1",
          "scope": "machine"
        }
      }],
      "oidc": {
        "audience": "https://pkg.hexor.cy",
        "trusted": [{
          "repository": "house-of-vanity/tsunagi",
          "repository_id": "1401608943",
          "owner_id": "4666566",
          "workflow_ref": "house-of-vanity/tsunagi/.github/workflows/release.yml"
        }]
      }
    }

Add source records to extend coverage. Each source is an explicit owner/repo;
whole-organization discovery is intentionally not enabled in the initial pilot.
A Gitea source uses forge "gitea" and api_base_url
"https://your-gitea.example/api/v1". Optional GITHUB_TOKEN/GITEA_TOKEN can
authenticate release metadata requests for rate limits. Release asset download
is anonymous and restricted to approved origins, so private binary import is
not enabled. GitHub App authentication and organization discovery are future
extensions; an OIDC workflow identity is not GitHub API access.

- asset_patterns: anchored regular expressions (filename only). Do not allow
  proprietary bundles, unrelated attachments or secret files.
- required_asset_patterns: optional anchored expressions requiring each artifact
  category before the release can be published.
- import_history: false by default; imports newest stable and newest preview
  from the first release page, then reconciles new releases. true traverses
  the configured bounded history_pages.
- description: optional short package or container description (up to 240 characters), shown in the storefront.
- applications, source application/component, artifact_components and install method components: optional declarative [application/component catalog](docs/components.md). Old sources remain single-component applications, and existing release records and WinGet manifests stay compatible.
- icon_url: optional explicit HTTPS image; rendered by browser, never fetched
  by service. depends_on: optional list of repository IDs for visual grouping.
- winget: optional explicit installer metadata. No installer is inferred from
  filename alone. include_prereleases defaults false to keep stable installs
  stable. Preview downloads remain visible in catalog.
- Pollable repositories must publish valid SemVer or safe two-component tags starting with v (for example v1.4); display names and artifact paths retain the exact tag/version. Optional min_version prevents importing releases older than an operator-approved version.
- install_methods: optional explicit display-only instructions for package managers
  and direct files. Each method has platform, label, optional setup_lines array,
  install_command, source_url, format, anchored asset_pattern and
  include_prereleases (false by default) and prerelease_only (optional RC-only). These describe an existing feed,
  not a newly indexed release. A method can use "{asset}" in its install
  command to substitute the exact filename after selecting precisely one
  mirrored artifact with its asset pattern or format. For example:

      {
        "platform": "linux",
        "label": "Debian / Ubuntu - local DEB",
        "asset_pattern": "^tsunagi-gui_.*_amd64\\.deb$",
        "format": "deb",
        "install_command": "sudo apt install ./{asset}"
      }

  This yields a direct download and the exact local-file command, and is
  not advertised as an APT feed. Never put a credential in a method. For
  native repository instructions label the channel/latest explicitly; the
  existing feed is maintained by its publisher. WinGet instructions are
  produced automatically only for verified eligible installers and include
  the exact release version. Demo commands and data are illustrative only.
- The raw storage ACL should restrict write permission to
  package-hub/catalog.json and configured repository path prefixes.
  Permit anonymous reads for the mirrored, intentionally public artifacts only.
  Existing OpenArtifact, Pacman, F-Droid and Homebrew sources remain unchanged.

## Native Pacman pilot

An explicitly configured source can set (Furumi TUI pilot example)
pacman_publish={"package":"furumi","architecture":"x86_64"}.
An approved stable release's exact versioned package is published to
/repos/hexor-pacman/os/x86_64/furumi-<version>-<pkgrel>-x86_64.pkg.tar.zst
using the same verified temp file and scoped token; OpenArtifact handles native
indexing and validates package metadata. Existing objects are read and checked,
never overwritten on byte conflict. The catalog commits only after native
readback SHA-256 verification, and advertises the Arch feed only for verified
native publication. RC releases remain downloadable as raw artifacts only.
The mock HTTP test verifies exact paths, token, idempotence and conflict
rejection; real package indexing is a deployment test.

## Container images

Optional top-level containers entries are read-only Docker Hub metadata:

    {"image":"ultradesu/furumusic","name":"Furumusic Server","source_url":"https://hub.docker.com/r/ultradesu/furumusic","depends_on":[]}

The registry remains the source of truth. The independent poll inspects bounded
tag metadata without pulling any layers, selects the newest stable version tag
starting with v and exposes the exact Docker pull command, digest (when given),
platforms and last update in /api/v1/catalog. Failures mark only the container
entry degraded and never prevent binary release catalog updates.

## Publication

Use the versioned reusable workflow documented in [docs/ci.md](docs/ci.md)
after a project's release assets are published to GitHub. Polling is the
fallback if notifications are lost. POST /api/v1/releases accepts only
{"repository":"owner/repo","tag":"v1.2.3"} with a GitHub OIDC bearer token.
The authenticated request returns success only after the exact release is verified
and committed to the remote catalog (or was already present). HTTP 502 requests
a retry of this tag. The catalog reflects only committed artifacts.
No download URL is accepted from the caller. The fixed GitHub OIDC issuer and
JWKS, RS256 signature, intended audience, expiry, numeric owner/repository IDs,
exact caller workflow, tagged ref and push event are verified.

The service downloads allowlisted assets using bounded streaming to a temp
file, computes SHA-256 and verifies declared size (and upstream digest when
provided). Artifact bytes are uploaded via OpenArtifact raw PUT with the
scoped bearer and checked through anonymous GET before publication. An existing
immutable object is never overwritten with differing content. A changed file
under the same release tag is rejected; publish a new tag. An upstream
temporarily missing file doesn't erase an already-published version.

The remote storage layout under the configured prefix is:

    owner/repo/v1.2.3/<sha256>/package.exe
    owner/repo/v1.2.3/manifests/<manifest-sha256>.json
    catalog.json

The immutable metadata manifest is written and verified first, followed by
the mutable schema-versioned remote catalog index; the cache is updated last.
The commit is serialized, with GET readback checking exact bytes. A failed
remote write doesn't update the visible cache. On a fresh start the service
hydrates its entire catalog from this index (independent of import_history)
and filters it against current source configuration; an unavailable index
suspends new publication instead of assuming an empty repository. Only HTTP
404 denotes an initial empty repository. Back up the OpenArtifact repository;
the local cache may be deleted at any time. If storage offers multiple
independent writers in the future, replace the single-writer design with an
atomic compare-and-swap index protocol.

Package Hub never re-signs signed installers/APKs or changes package IDs. Native
signing for existing formats remains with the producers and their repository
publisher. Native Pacman or F-Droid index migration is not part of this pilot;
those install sources continue to work independently. The Hub catalog provides
direct mirrored downloads and the WinGet source.

## Public interface

- / — public browser UI with metadata and download links.
- /api/v1/catalog — machine-readable catalog and sync counts/status.
- /healthz and /readyz — process ready; storage reconciliation state is visible
  separately (ready/syncing/degraded/demo).
- /winget/information, /winget/manifestSearch, and
  /winget/packageManifests/{PackageIdentifier} — REST source 1.0.0
  implemented against Microsoft's published WinGet REST Source contract.

Add source once:

    winget source add --name hexor-hub --arg https://pkg.hexor.cy/winget --type Microsoft.Rest
    winget search --source hexor-hub
    winget install --exact --id Hexor.Tsunagi --source hexor-hub

The existing pre-indexed source is not removed or changed. WinGet CLI requires
trusted HTTPS; the real-client deployment test is performed on the publicly
routed service after the pilot is deployed. Local tests exercise the actual
HTTP source routes, no-result 204, filters, specific version retrieval and the
SHA-256 field without modifying the Windows configuration.

## Local UI demonstration (no external network)

The explicitly marked loopback-only demo uses synthetic metadata, no outbound
polling or uploads, and no actual installers. In PowerShell from the repository:

    $env:PACKAGE_HUB_CONFIG='examples/demo-config.json'
    $env:PACKAGE_HUB_DEMO_CATALOG='examples/demo-catalog.json'
    cargo run --locked

Open http://127.0.0.1:8787. Production never sets PACKAGE_HUB_DEMO_CATALOG.
The demo uses placeholder asset URLs and displays the demo status.

### Opt-in Windows release candidates

A source can configure a separate preview identifier inside its WinGet metadata
(e.g. Hexor.Buddy.Preview). It must not also enable include_prereleases on the
stable identifier. Only prereleases appear in the preview identifier; stable
search and manifest responses are unchanged. Preview manifests deliberately omit
the stable ProductCode to avoid associating the installed stable application
with an RC package. The explicitly selected official installer can upgrade the
same application in-place.

Example: winget install --id Hexor.Buddy.Preview --source hexor-hub --exact --version 0.4.2-rc2
