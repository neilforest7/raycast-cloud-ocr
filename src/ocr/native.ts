// Native helper bridge: the Swift helper on macOS, the Rust helper on Windows.
// Both return the same JSON envelope (see helper-result.ts), so callers stay
// platform-neutral. Each import is stubbed on the other platform during
// development, so only the current platform's helper is ever called.
import * as rust from "rust:../../rust";
import * as swift from "swift:../../swift";

export interface NativeHelper {
  captureImage(
    fullscreen: boolean,
    keepImage: boolean,
    playSound: boolean,
  ): Promise<string>;
  clipboardImage(): Promise<string>;
  snapshotClipboard(): Promise<string>;
  restoreClipboard(id: string, expectedChangeCount: number): Promise<string>;
  clipboardChangeCount(): Promise<string>;
}

interface RustHelper {
  capture_image(
    fullscreen: boolean,
    keepImage: boolean,
    playSound: boolean,
  ): Promise<string>;
  clipboard_image(): Promise<string>;
  snapshot_clipboard(): Promise<string>;
  restore_clipboard(id: string, expectedChangeCount: number): Promise<string>;
  clipboard_change_count(): Promise<string>;
}

function rustHelper(): NativeHelper {
  const helper = rust as unknown as RustHelper;
  return {
    captureImage: (fullscreen, keepImage, playSound) =>
      helper.capture_image(fullscreen, keepImage, playSound),
    clipboardImage: () => helper.clipboard_image(),
    snapshotClipboard: () => helper.snapshot_clipboard(),
    restoreClipboard: (id, expectedChangeCount) =>
      helper.restore_clipboard(id, expectedChangeCount),
    clipboardChangeCount: () => helper.clipboard_change_count(),
  };
}

export const native: NativeHelper =
  process.platform === "win32"
    ? rustHelper()
    : (swift as unknown as NativeHelper);
