// AudioWorkletGlobalScope has no TextDecoder/TextEncoder in some browsers,
// but the wasm-bindgen glue creates a TextDecoder when it loads. This minimal
// UTF-8 fallback must be imported *before* the glue. Strings only cross the
// boundary on error paths, so speed doesn't matter here.

const g = globalThis as Record<string, unknown>;

if (typeof g.TextDecoder === "undefined") {
  g.TextDecoder = class {
    decode(bytes?: Uint8Array): string {
      if (!bytes) return "";
      let out = "";
      for (let i = 0; i < bytes.length; ) {
        const c = bytes[i++];
        if (c < 0x80) {
          out += String.fromCharCode(c);
        } else if (c < 0xe0) {
          out += String.fromCharCode(((c & 0x1f) << 6) | (bytes[i++] & 0x3f));
        } else if (c < 0xf0) {
          out += String.fromCharCode(
            ((c & 0x0f) << 12) | ((bytes[i++] & 0x3f) << 6) | (bytes[i++] & 0x3f),
          );
        } else {
          out += String.fromCodePoint(
            ((c & 0x07) << 18) |
              ((bytes[i++] & 0x3f) << 12) |
              ((bytes[i++] & 0x3f) << 6) |
              (bytes[i++] & 0x3f),
          );
        }
      }
      return out;
    }
  };
}

if (typeof g.TextEncoder === "undefined") {
  g.TextEncoder = class {
    encode(s = ""): Uint8Array {
      const out: number[] = [];
      for (const ch of s) {
        const cp = ch.codePointAt(0)!;
        if (cp < 0x80) out.push(cp);
        else if (cp < 0x800) out.push(0xc0 | (cp >> 6), 0x80 | (cp & 63));
        else if (cp < 0x10000)
          out.push(0xe0 | (cp >> 12), 0x80 | ((cp >> 6) & 63), 0x80 | (cp & 63));
        else
          out.push(
            0xf0 | (cp >> 18),
            0x80 | ((cp >> 12) & 63),
            0x80 | ((cp >> 6) & 63),
            0x80 | (cp & 63),
          );
      }
      return new Uint8Array(out);
    }
    encodeInto(s: string, view: Uint8Array) {
      const bytes = this.encode(s);
      const written = Math.min(bytes.length, view.length);
      view.set(bytes.subarray(0, written));
      return { read: s.length, written };
    }
  };
}

export {};
