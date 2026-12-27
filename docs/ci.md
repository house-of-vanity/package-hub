# Release automation

The Package Hub image ships to Docker Hub only on version tags such as `v0.1.1`.
Every successful build publishes the same image under its immutable version tag
and mutable `latest`; HomeLab deploys `docker.io/ultradesu/package-hub:latest`
(Linux amd64) with `imagePullPolicy: Always`. Existing pods must be restarted
(or rolled out) to pull a newer digest. Configure GitHub Actions secrets `DOCKERHUB_USERNAME` and
`DOCKERHUB_TOKEN` with read/write access to this Docker Hub repository.
Use a public repository, or supply a Kubernetes image pull secret if private.
If available, enable immutable version tags (excluding `latest`) in the Docker Hub repository
settings too; the workflow already refuses to publish over an existing tag and
rejects ambiguous registry errors. For a local check run `cargo test --locked`;
publishing the Git tag triggers the Docker build.

## Producer integration

After your existing verified GitHub release job finishes, add a single reusable
workflow call. No cross-repository PAT or Package Hub key is stored in producer
repositories. The actual repository owner/repository IDs and original caller
workflow must be registered in Package Hub's configuration.

```yaml
  package-hub:
    needs: publish
    if: github.server_url == 'https://github.com' && startsWith(github.ref, 'refs/tags/v')
    permissions:
      contents: read
      id-token: write
    uses: house-of-vanity/package-hub/.github/workflows/publish-packages.yml@v0.1.0
    with:
      required: true
```

During pilot testing, use `required: false` to keep a failed notification from
breaking established publishing, and restrict the job using an opt-in repository
variable. The action only accepts GitHub tag pushes; Gitea OIDC has a different
issuer, so Gitea-hosted public releases are discovered by the server's polling
configuration instead.

On the trusted release job the wrapper obtains a GitHub Actions OIDC token for
audience `https://pkg.hexor.cy` and sends `POST /api/v1/releases`:

```json
{"repository":"house-of-vanity/tsunagi","tag":"v0.1.0"}
```

The server independently verifies the token, source, current tag and release
assets against its configuration. It imports only allowed assets, with hashes
and size verified, never blindly trusting a caller-supplied download URL. The
same release can be notified more than once. A missed notification can be
reconciled from the source, with optional history controlled by the ConfigMap.
Starting a new package source is normally just a catalog configuration entry
and, if push is desired, its scoped OIDC trust configuration.

Existing APK/package signing remains in each producer's trusted signing
pipeline; Package Hub must not manufacture Android signing identities nor
re-sign an existing APK. Native package indexes (e.g. WinGet REST metadata) are
derived from verified assets without rebuilding the software.

## Shared Rust build

For a simple crate, the optional `rust-build.yml` reusable workflow handles
the locked release binary build, Rust/target cache and artifact upload. The
caller can select native runners and targets; it still owns OS-specific SDKs,
package recipes, signing and final release. It is not a cross-compiler or a
replacement for project-specific installers.

```yaml
  build:
    uses: house-of-vanity/package-hub/.github/workflows/rust-build.yml@v0.1.0
    with:
      binary: my-app
      toolchain: '1.100.0'
      matrix: >-
        {"include":[
          {"runner":"ubuntu-24.04","target":"x86_64-unknown-linux-gnu","artifact":"my-app-linux"},
          {"runner":"windows-2025","target":"x86_64-pc-windows-msvc","artifact":"my-app-windows"},
          {"runner":"macos-15","target":"aarch64-apple-darwin","artifact":"my-app-macos"}
        ]}
```

The caller's package/publish job downloads these named artifacts, adds its own
distribution files and signs/packages once. Existing Tsunagi and RA2-specific
builds need not be rewritten.

## Native WinGet source

Once the pinned Package Hub image is running and its source has imported an
installer, users add its native REST source in PowerShell as administrator:

```powershell
winget source add --name hexor-hub --arg https://pkg.hexor.cy/winget --type Microsoft.Rest
winget source update --name hexor-hub
winget search --source hexor-hub
```

The existing WinGet indexed source remains available during migration. The REST
API serves generated manifests and points to immutable binaries in OpenArtifact;
no separate Windows index builder is needed for the new source. Do not disable
the legacy source until the new one is verified with real clients.
