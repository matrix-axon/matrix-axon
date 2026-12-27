/**
 * The last segment of a path, for either separator, or `fallback` when the
 * path has no usable last segment.
 *
 * One function for the two places a path has to be reduced to a name, which
 * make opposite mistakes if they drift. The save dialog (`platform/tauri.ts`)
 * is handed `content.filename` or `content.body` off a room event, which is
 * to say a string whoever sent the media chose — `../../.config/autostart/
 * evil.desktop` is a filename as far as the room is concerned — and it must
 * never reach the dialog as a `defaultPath` with a directory in it. The native
 * drop path (`media/dropped-file.ts`) is handed a real OS path and must not
 * show `C:\Users\…` to the user or send it to the room as the filename.
 *
 * Both separators are checked on every platform rather than branching on the
 * host: a Windows name can reach a Linux client through a room, a shared
 * volume or a test, and the reverse.
 *
 * `''`, `.` and `..` are not names. A save dialog handed `''` shows nothing
 * to save as, and a `File` called `..` is a filename nobody typed either, so
 * both fall back instead.
 */
export function basename(path: string, fallback = 'download'): string {
  const last = path.split(/[/\\]/).pop() ?? ''
  const trimmed = last.trim()
  return trimmed === '' || trimmed === '.' || trimmed === '..'
    ? fallback
    : trimmed
}

/**
 * The name the server gives an uploaded file: it applies the same rule as
 * `basename` (`normalize_filename` in `axon-api`'s `routes/uploads.rs`), and
 * refuses a file that has no usable name.
 */
export function uploadedName(file: File): string {
  return basename(file.name, file.name)
}

/** The extension iOS needs to see a shared file as a photo or video. */
const MEDIA_EXTENSIONS: Record<string, string> = {
  'image/jpeg': 'jpg',
  'image/png': 'png',
  'image/gif': 'gif',
  'image/webp': 'webp',
  'image/heic': 'heic',
  'image/heif': 'heif',
  'video/mp4': 'mp4',
  'video/quicktime': 'mov',
}

/**
 * `name` with an extension for `mimetype` when it has none.
 *
 * The share sheet types a file by its extension, not by the MIME type handed
 * to `File`. A name off a room event is often extensionless — a bridge puts
 * `image` in `body` — and an extensionless JPEG reaches the sheet as generic
 * data, which gets Files and Messages but no "Save Image". A name that already
 * has an extension is left alone, right or wrong: the sender chose it.
 */
export function withMediaExtension(
  name: string,
  mimetype: string | null | undefined,
): string {
  if (/\.[A-Za-z0-9]{1,5}$/.test(name)) {
    return name
  }
  const extension =
    mimetype === null || mimetype === undefined
      ? undefined
      : MEDIA_EXTENSIONS[mimetype.toLowerCase()]
  return extension === undefined ? name : `${name}.${extension}`
}
