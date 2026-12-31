"use strict";
// Worker: HEIC/HEIF -> JPEG, because the browser cannot show these. Used by viewer.js in both versions of the program.
// Windows itself needs the paid HEVC extension for them, so the decoder (libheif) comes with the program.
// In: {url}. Out: {blob} or {error}.
importScripts("/static/libheif/libheif.js");
let lib = null;

const isHeif = (b) => b.length > 12 && String.fromCharCode(...b.subarray(4, 8)) === "ftyp";

// iPhones shoot in Display P3; read as sRGB, the colours would come out faded. The profile's name is in the file header.
function isP3(b) {
  const head = new TextDecoder("latin1").decode(b.subarray(0, 1 << 16)).replace(/\0/g, "");
  return /Display P3|DCI-P3 D65/.test(head);
}

async function convert(url) {
  const r = await fetch(url);
  if (!r.ok) throw new Error("HTTP " + r.status);
  const bytes = new Uint8Array(await r.arrayBuffer());
  if (!isHeif(bytes)) return new Blob([bytes]);   // a phone may hand over a JPEG under this name
  if (!lib) {
    const w = await fetch("/static/libheif/libheif.wasm");
    if (!w.ok) throw new Error("libheif.wasm: HTTP " + w.status);
    lib = libheif({ wasmBinary: await w.arrayBuffer() });
    await lib.ready;
  }
  const dec = new lib.HeifDecoder(), images = dec.decode(bytes);
  try {
    const img = images.find(x => x.is_primary()) || images[0];
    if (!img) throw new Error("no image in the file");
    // libheif has already turned the photo the way the file says
    const w = img.get_width(), h = img.get_height(), colorSpace = isP3(bytes) ? "display-p3" : "srgb";
    const px = new ImageData(w, h, { colorSpace });
    if (!await new Promise(done => img.display(px, done))) throw new Error("cannot decode");
    const c = new OffscreenCanvas(w, h);
    c.getContext("2d", { colorSpace }).putImageData(px, 0, 0);
    return await c.convertToBlob({ type: "image/jpeg", quality: 0.95 });
  } finally {
    for (const x of images) x.free();
    if (dec.decoder) lib.heif_context_free(dec.decoder);
  }
}

onmessage = async (e) => {
  try { postMessage({ blob: await convert(e.data.url) }); }
  catch (err) { postMessage({ error: String(err) }); }
};
