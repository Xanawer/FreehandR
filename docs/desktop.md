# Desktop workbench

`freehand app` opens the native Rust window. The optional **Freehand Workbench** runs the upstream Electron
shell with the same Rust command-line program and web service. It adds the file browser, document previews,
Git worktrees and merge tools, saved project commands, integrated terminals, Inbox and Service Health.
The same panels are available in a browser with `freehand web`.

## Build and run

From the checkout, with the Rust toolchain and Node.js 22.12 or later, run

```sh
cd desktop
npm ci
npm test
npm run app
npm run smoke
cd ..
target/release/freehand app --workbench
```

On macOS, verify the bundle signature, packaged licenses and CLI version with
`scripts/check-app.sh "build/workbench/mac-arm64/Freehand Workbench.app"` from the repository root.
`scripts/build-app.sh` performs the same checks for the native app.

The first build downloads Electron and packages a locked Cargo release. It writes a local app under
`build/workbench/`. It never publishes a release. On macOS the app is ad hoc signed for local use.
You can keep **Freehand Workbench.app** beside **FreehandR.app**. On Linux keep the unpacked directory
together. For another location, set `FREEHAND_WORKBENCH` to the absolute path of the workbench executable.
To update both apps in `~/Applications` from `main`, run [`freehandr update --all`](../README.md#get-fixes-from-main).
For other locations or unpushed edits, rebuild from your checkout.

Select **Open in workbench** on a conversation in the native window, or use
`freehand --resume ID app --workbench`. A second launch brings the open window forward and selects the
conversation. Without an ID the app restores its last selection. Edits in a draft stay in the window
where you typed them. Send or save work before switching.

## Local Mac disk image

After `npm run app`, return to the repository root. Run the commands below to build the native app and
package both apps for this Mac.

```sh
scripts/build-app.sh
scripts/local-dmg.sh
```

The script checks the signatures, bundled licenses and CLI versions. It compares the Mach-O identifiers
of the two Rust executables to catch a stale build even when both versions match. Rebuild both apps from
the same checkout if the identifiers differ. The verified image and its SHA-256 checksum go in `dist/` with
`local` and the architecture in their filenames. Open the image and copy both apps to the same folder to
keep **Open in workbench** available. The ad hoc signatures are for local use. This step leaves the shell's
`freehand` command alone and does not publish or notarize the apps.

## Local service

The workbench asks the Rust executable for a private loopback service. It uses the same sessions,
credentials and settings in `FREEHAND_HOME` as the CLI. Closing the window leaves running turns and terminals
alone. The service stops after ten idle minutes. When the executable changes, an older service stays in
use until it can safely stop. Service Health includes backup and recovery controls for broken settings.
Keep the service address and `web.json` private.

## Development

`npm start` uses the release executable in this checkout, falling back to the debug build. Set
`FREEHAND_BIN` to an absolute path to select a specific Rust build. The packaged app carries its own copy.
The shell never searches the current project or the shell's search path for a CLI.

`npm run smoke` opens a hidden window on a disposable profile, loads a conversation, checks the native bridge
and waits for the temporary service to exit. It needs a graphical session and makes no model call.
Pass an app executable to test a packaged build, for example on Apple Silicon from `desktop/`,

```sh
npm run smoke -- "../build/workbench/mac-arm64/Freehand Workbench.app/Contents/MacOS/Freehand Workbench"
```

To check the phone layout, run `cargo build --locked` from the checkout after editing the web assets.
Then run `npm run test:mobile` in `desktop/` with its dependencies installed. This test loads the browser
interface in Chromium with touch emulation. It checks phone layouts in portrait and landscape, including
the reduced height above a keyboard. It compares streamed replies with fresh renders, switches chats during
undo and worktree setup, reloads a Git commit draft and simulates a dropped send acknowledgement.
The test uses a temporary project and profile, needs a graphical session and makes no model calls.
