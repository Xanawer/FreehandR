# Publishing FreehandR

Use [Actions → Release](https://github.com/Xanawer/FreehandR/actions/workflows/release.yml) on `main`.
There is no release on push. The workflow must first be merged to the default branch.

Mac jobs use the GitHub-hosted Apple Silicon `macos-26` image by default. If GitHub cannot allocate that
image, choose `macos-15` in the form or pass `-f macos_image=macos-15` on a fresh run. The selection applies
to signing, submission and stapling together. Both images build the same arm64 target.

| Destination | Where people download it | Requirements |
| --- | --- | --- |
| `preview` (default) | The run's **preview** artifact for seven days | Repository access; no release or tag |
| `public-preview` | Ordinary **preview** artifact with public update links | `FH_DOWNLOADS_REPO`; no release or tag |
| `private-preview` | Encrypted packages for three days | Public age recipient and, for Mac, a separate notary transfer key |
| `repository` | [Releases](https://github.com/Xanawer/FreehandR/releases) | Built-in token; repository access |
| `public-downloads` | Releases in a **separate** public repository | One-time setup below; no source sync |

The archive is a Linux x86-64 CLI (Ubuntu 22.04 / glibc 2.35 or newer) with terminal, ACP and local web
interfaces. **Include the signed and notarized Apple Silicon DMG** adds the native macOS 13+ app and its
CLI. The optional Electron workbench is not shipped. Never publish the local ad-hoc DMG or host the agent's
loopback web service on a public server.

## Encrypted preview

Ordinary workflow artifacts are visible to signed-in readers of a public repository. Use `private-preview`
when only the recipient should be able to open the packages. It uses the configured downloads host for
updates, or the source repository if unset. It creates no release, draft, tag or Homebrew update.

Install [age](https://github.com/FiloSottile/age) 1.4 or newer on the machine receiving the files. Keep both
identities outside your checkout. Use a separate temporary identity for the intermediate signed DMG so that
the signing and notarization jobs can stay on different runners. Only the public recipient goes into the form.
For example, with a fresh notary identity and no existing `FH_PREVIEW_NOTARY_IDENTITY` in `apple-signing`, run the following commands.

```sh
umask 077
mkdir -p "$HOME/.config/freehandr-preview"
keys="$HOME/.config/freehandr-preview"
age-keygen -o "$keys/recipient"
age-keygen -o "$keys/notary"
gh secret set FH_PREVIEW_NOTARY_IDENTITY --env apple-signing < "$keys/notary"
gh workflow run release.yml --ref main -f version=0.2.2 -f destination=private-preview -f macos=true \
  -f recipient="$(age-keygen -y "$keys/recipient")"
```

For Linux only, skip the two notary commands and set `macos=false`. Wait for the run to succeed. Download
only `package-linux` and, if selected, `package-macos`. The `signed-dmg` artifact is an intermediate without
the stapled ticket. For both platforms, from a clean checkout of the commit built by that run:

```sh
gh run download RUN_ID -n package-linux -n package-macos -D encrypted
mkdir dist
for file in encrypted/package-*/*.age; do
  name="$(basename "$file" .age)"
  age -d -i "$keys/recipient" -o "dist/$name" "$file"
done
scripts/github-release.sh preview both
(cd dist && shasum -a 256 -c SHA256SUMS)
xcrun stapler validate dist/*.dmg
spctl --assess --type open --context context:primary-signature -v dist/*.dmg
```

After notarization and verification, remove the temporary secret with
`gh secret delete FH_PREVIEW_NOTARY_IDENTITY --env apple-signing` and remove its local copy. Keep the recipient
identity until the packages have been recovered. The workflow uploads only encrypted packages in this mode.

## First release and subsequent versions

1. Check `version` under `[package]` in `Cargo.toml`. An unreleased version can be used as-is. For a new
   version run `scripts/bump-version.sh --print` first, then `scripts/bump-version.sh`. With no local
   `Upstream` branch this increments the Rust revision of the tracked Python version. Review the Cargo,
   runtime and desktop manifest/lockfile changes together, then merge the intended release commit into `main`.
2. Choose **Run workflow**, branch `main`, enter the exact version **without** `v` (e.g. `0.1.5-r1`),
   leave `preview` selected and run. For Linux only, no signing secrets are needed. The CLI equivalent is:

   ```sh
   gh workflow run release.yml --ref main -f version=0.1.5-r1 -f destination=preview -f macos=false
   ```

3. Download and unzip **preview**. Follow `release-notes.md` in a fresh directory on each target platform.
   Confirm `--version`, `doctor` and the app launch. Use a disposable `FREEHAND_HOME` for smoke tests.
4. On the same reviewed commit, run again with `repository` or `public-downloads`. Select macOS **before**
   publishing if you want both platforms. This is a fresh tested build, not promotion of the preview bytes.
   The destination controls the URL printed by the installed `update` command. To distribute to both hosts,
   run once per destination. Keep both runs on the same source commit.
5. Open the release and check its installers from a user account. Share `/releases/latest` for current builds
   or `/releases/tag/v<version>` for a pinned release. The latest link always points at the last published
   version, so include the DMG on subsequent releases if you support Mac users.

The workflow checks the version and `main`, tests the selected builds, uploads only the expected packages and
`SHA256SUMS` to a draft, and compares GitHub's SHA-256 digests with the local bytes before publishing. A changed
source head, existing release or tag, missing package, failed signing, or mismatched digest stops publication.
If an upload fails, inspect and remove only the **unpublished draft** before retrying. Never replace a released
asset or move a tag: fix forward with a new version. Consider enabling immutable releases on each destination.
Restrict the publishing environments (`repository`, `public-downloads`, `apple-signing`) to `main` and require
reviewers where the GitHub plan allows. Review changes to workflows and packaging scripts before running them.

## Public downloads without exposing the source repository

1. Create an **independent, public** repository under the same owner, e.g. `Xanawer/FreehandR-releases`.
   Don't fork or mirror this repo. Copy **only** [the download page](../packaging/downloads/README.md) into
   its root as `README.md`, replacing `Xanawer/FreehandR-releases` if needed. Commit it to initialize the repo.
   The public tag refers to the public site's commit, **not** a private source commit. GitHub's automatic source
   archives will contain only that public repository. Keep the Actions run as the source revision record.
2. In the **source repository**, set the Actions **repository variable** `FH_DOWNLOADS_REPO` to the public
   `owner/name`. For direct publishing from Actions, create the `public-downloads` environment. Give it the secret `FH_DOWNLOADS_TOKEN`: a
   fine-grained token limited to the **public downloads repository only**, with **Contents: read and write**.
   The regular Actions token can't publish across repositories. Don't put a token in the site or a download URL.
3. Publish with `public-downloads`. The public Releases page hosts the files. For an optional landing page,
   enable **Settings → Pages → Deploy from a branch → main / (root)** in the **public repo only**. Its README
   doubles as the site entry page; GitHub Pages serves the instructions, not the binaries. The example address
   is `https://xanawer.github.io/FreehandR-releases/`. A custom domain can be configured there later.

### Public builds without a cross-repository token

Choose `public-preview` to test the public update URL **without publishing**. Select macOS for both
platforms. Both preview choices are read-only; only `public-downloads` and `repository` can publish from
Actions. For manual publication, use a fresh checkout of the same `main` commit, a local `gh` login with
write access to the downloads repo, and the successful `public-preview` run's `preview` artifact. Verify
its checksums and test the installers before publishing. Never promote a regular `preview` build: its
update link points to the source repository.

```sh
export FH_DOWNLOADS_REPO=Xanawer/FreehandR-releases
scripts/promote-preview.py RUN_ID            # verify only; use the number in the Actions run URL
scripts/promote-preview.py RUN_ID --publish  # verify again and publish both installers with your gh login
```

The command requires both packages. It checks the workflow, version, commit, ZIP digest and installer
checksums in a temporary directory. It never uploads a local build or sends your `gh` login to Actions.

## Apple signing (optional)

Create the `apple-signing` environment in the **source** repo. Set these environment secrets, not variables:

| Secret | Value |
| --- | --- |
| `APPLE_CERTIFICATE_BASE64` | Base64 of the protected Developer ID Application `.p12` with private key |
| `APPLE_CERTIFICATE_PASSWORD` | Export password for that `.p12` |
| `APPLE_TEAM_ID` | Developer team matching the certificate |
| `APPLE_API_KEY_BASE64` | Base64 of the App Store Connect team API key `.p8` for notarization |
| `APPLE_API_KEY_ID` | API key ID |
| `APPLE_API_ISSUER` | Issuer UUID |

On macOS, pipe file contents straight into `gh secret set`, for example:

```sh
base64 -i /path/to/DeveloperID.p12 | gh secret set APPLE_CERTIFICATE_BASE64 --env apple-signing
base64 -i /path/to/AuthKey.p8 | gh secret set APPLE_API_KEY_BASE64 --env apple-signing
```

Keep originals outside the checkout. A fresh hosted Mac imports the identity into a temporary keychain after
running tests, signs the app and DMG, and removes the temporary keychain. Separate Mac jobs submit the
private `signed-dmg` artifact, then wait for Apple, staple and validate the ticket. Only the validated
`package-macos` can enter a release. If Apple takes longer than 30 minutes, wait for acceptance and
**re-run failed jobs** within the three-day artifact lifetime. Retry `macos`, not the entire run: it
uses the original submission ID and signed bytes. A failed Mac job blocks the whole selected release.

For a **Mac-only** release from a clean, pushed Apple Silicon checkout, use the existing local flow instead:
install the Developer ID Application identity, copy `scripts/notarize.env.example` to `.env.notarize`, fill it
in and run `scripts/publish.sh` with `gh` authenticated. This publishes to the source repository and uses the
same draft and verification checks. `scripts/release.sh --notarize` builds without publishing.

## Optional Homebrew tap

After a **public** DMG release, check out the matching source version. Use a separate, initialized, public
`Xanawer/homebrew-apps` tap cloned beside this repo. Set `FH_TAP_REPO` and `FH_TAP_DIR` if using another tap.

```sh
FH_DOWNLOADS_REPO=Xanawer/FreehandR-releases scripts/update-tap.sh --no-push
git -C ../homebrew-apps show HEAD -- Casks/freehand-rust.rb
```

The script downloads the DMG and matching manifest, verifies the hash and commits the cask **in the tap**.
Review and push that commit from the tap to `main` when ready. Users can then run
`brew install --cask Xanawer/apps/freehand-rust` and `brew upgrade --cask freehand-rust`.
No tap write token is needed in the source repository.
