# AGENTS.md

Raycast extension: screen/clipboard OCR via an OpenAI-compatible vision API. Commands live in `src/`, the native screen-capture helpers in `swift/` (macOS) and `rust/` (Windows); `src/ocr/native.ts` picks one per platform. Both must return the JSON envelope parsed in `src/ocr/helper-result.ts`.

## Develop

- `npm run dev` (`ray develop`) registers a **development** copy in Raycast with hot reload.
- Stop it with Ctrl+C. Killing the process leaves a stale dev entry, and Raycast then lists every command several times. Remove extras in Raycast Settings → Extensions.
- Uninstall the dev copy when done, so it doesn't duplicate the installed store version.
- `npm run lint` must pass before publishing.

## Publish

- Private extension in the `neilforest-team` organization (`owner` in `package.json`). Not on the public Store.
- Release: bump `version` in `package.json`, then `npm run publish` from a clean `main`. Installed copies update automatically.
- Publish from macOS: the release build compiles Swift (needs Xcode) and cross-compiles the Windows Rust helper (needs `rustup target add x86_64-pc-windows-msvc` and `cargo install cargo-xwin`). Publishing from Windows fails on the Swift step.
- The CLI must be logged in as `neilforest` (`npx ray profile`; `npx ray login` if not).
- If Raycast shows "Extension not found" for `neilforest-team/cloud-ocr`, the app's sign-in is stale: sign out and back in under Settings → Account.
- Store page: https://www.raycast.com/neilforest-team/cloud-ocr
