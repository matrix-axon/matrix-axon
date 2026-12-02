import type * as PdfjsLib from 'pdfjs-dist'

/**
 * pdf.js, loaded on first use with its worker configured.
 *
 * Both the viewer (`PdfViewer.tsx`, ADR 0072) and the send-time first-page
 * thumbnail (`pdf-probe.ts`, ADR 0142 § 7) come through here, so the ~440 KB
 * library and its worker stay out of the main bundle until a PDF is opened
 * or sent.
 */
export async function loadPdfjs(): Promise<typeof PdfjsLib> {
  const pdfjs = await import('pdfjs-dist')
  // The worker is a separate asset; Vite rewrites this URL at build time.
  pdfjs.GlobalWorkerOptions.workerSrc = (
    await import('pdfjs-dist/build/pdf.worker.min.mjs?url')
  ).default
  return pdfjs
}
