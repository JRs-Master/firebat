// A file's type by its extension, for when the browser's claim is empty or an OS guess.
//
// Browsers take file.type from the operating system's registry. Windows leaves .hwpx and .md
// empty and calls .csv "application/vnd.ms-excel", so a receiver that names its types would refuse
// files it does take. A picker fills the claim from the extension, and the server gate verifies it.

export const EXT_MIME: Record<string, string> = {
  pdf: 'application/pdf',
  docx: 'application/vnd.openxmlformats-officedocument.wordprocessingml.document',
  xlsx: 'application/vnd.openxmlformats-officedocument.spreadsheetml.sheet',
  pptx: 'application/vnd.openxmlformats-officedocument.presentationml.presentation',
  hwpx: 'application/vnd.hancom.hwpx',
  hwp: 'application/x-hwp',
  mid: 'audio/midi', midi: 'audio/midi',
  mp4: 'video/mp4', m4v: 'video/mp4', mov: 'video/quicktime', webm: 'video/webm',
  png: 'image/png', jpg: 'image/jpeg', jpeg: 'image/jpeg', gif: 'image/gif', webp: 'image/webp',
  md: 'text/markdown', markdown: 'text/markdown', txt: 'text/plain', csv: 'text/csv',
  zip: 'application/zip',
};

export function extOf(name: string): string {
  const m = /\.([A-Za-z0-9]+)$/.exec(name);
  return m ? m[1].toLowerCase() : '';
}

/** The type to claim for a picked file: the browser's when the receiver takes it, otherwise the
 *  extension's when the receiver takes that. With no list, any non-empty claim stands. */
export function claimedType(file: { name: string; type: string }, accept: string[] = []): string {
  const takes = (t: string) => !!t && (!accept.length || accept.includes(t));
  if (takes(file.type)) return file.type;
  const byExt = EXT_MIME[extOf(file.name)] ?? '';
  return takes(byExt) ? byExt : file.type;
}

/** An `<input accept>` for these types, plus the extensions of them an OS may not map. */
export function acceptAttr(types: string[]): string {
  const exts = Object.entries(EXT_MIME).filter(([, t]) => types.includes(t)).map(([e]) => `.${e}`);
  return [...types, ...exts].join(',');
}
