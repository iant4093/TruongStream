import type { CameraCapabilities } from '../types/ipc';

/** Frame details that lead each packed preview frame from `get_latest_frame`. */
export interface FrameMeta {
  gradedLen: number;
  ungradedLen: number | null;
  width: number;
  height: number;
  sourceWidth: number;
  sourceHeight: number;
  sequence: number;
  latencyMs: number;
  fps: number;
  capabilities: CameraCapabilities | null;
}

export interface FramePacket {
  meta: FrameMeta;
  graded: Blob;
  ungraded: Blob | null;
}

const textDecoder = new TextDecoder();

/**
 * Reads a packed frame: a little-endian u32 length, the JSON meta, then the graded JPEG
 * and the optional ungraded JPEG. Returns null for an empty reply (no new frame).
 */
export function decodeFramePacket(data: ArrayBuffer | Uint8Array | number[]): FramePacket | null {
  // Frames come from the app over IPC, never from shared memory, so a Uint8Array here is
  // always backed by a plain ArrayBuffer, which is what Blob needs.
  const bytes: Uint8Array<ArrayBuffer> =
    data instanceof Uint8Array
      ? (data as Uint8Array<ArrayBuffer>)
      : data instanceof ArrayBuffer
        ? new Uint8Array(data)
        : Uint8Array.from(data);
  if (bytes.byteLength < 4) return null;
  const metaLen = new DataView(bytes.buffer, bytes.byteOffset, 4).getUint32(0, true);
  const metaEnd = 4 + metaLen;
  if (metaEnd > bytes.byteLength) return null;
  const meta = JSON.parse(textDecoder.decode(bytes.subarray(4, metaEnd))) as FrameMeta;
  const gradedEnd = metaEnd + meta.gradedLen;
  const ungradedEnd = gradedEnd + (meta.ungradedLen ?? 0);
  if (ungradedEnd > bytes.byteLength) return null;
  return {
    meta,
    graded: new Blob([bytes.subarray(metaEnd, gradedEnd)], { type: 'image/jpeg' }),
    ungraded:
      meta.ungradedLen == null
        ? null
        : new Blob([bytes.subarray(gradedEnd, ungradedEnd)], { type: 'image/jpeg' }),
  };
}

let shownUrls: string[] = [];
let retiringUrls: string[] = [];

/**
 * Tracks the object URLs of the frames on screen. URLs from two frames back are released,
 * so memory stays flat without pulling a picture the window is still drawing.
 */
export function rotateFrameUrls(next: string[]): void {
  for (const url of retiringUrls) URL.revokeObjectURL(url);
  retiringUrls = shownUrls;
  shownUrls = next;
}

/** Releases every frame URL, for when the feed stops. */
export function releaseFrameUrls(): void {
  for (const url of [...retiringUrls, ...shownUrls]) URL.revokeObjectURL(url);
  retiringUrls = [];
  shownUrls = [];
}
